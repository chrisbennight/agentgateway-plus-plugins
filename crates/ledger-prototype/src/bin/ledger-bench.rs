//! THROWAWAY MEASUREMENT TOOL for the ledger prototype; nothing here carries over to the
//! companion service.
//!
//! Subcommands (each takes `--name value` options; see `bench/run.sh` for how they are used):
//!
//! - `keys`: create a signing key for the benchmark's tokens and its public key set (JWKS).
//! - `model`: a fake OpenAI-compatible model server that answers at once (or after a delay) with
//!   fixed token usage and echoes the request id header.
//! - `setup`: empty the ledger and give every benchmark user, team, and organization an hourly
//!   and a weekly budget.
//! - `load`: send chat requests through the gateways from many concurrent workers and report
//!   throughput, latency, and status codes over time.
//! - `overspend`: drive one user past a small limit with concurrent requests and measure how far
//!   spending went over, compared with the cost of requests not yet charged at that moment.
//! - `verify`: after a run, check that every answered request has its audit records and a charge,
//!   and that the running totals equal the charges.
//! - `duplicates`: send cost reports again and check that nothing is charged twice.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use jsonwebtoken::jwk::{Jwk, JwkSet, PublicKeyUse};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use ledger_prototype::REQUEST_ID_HEADER;
use ledger_prototype::charging::record;
use ledger_prototype::money::{NANOS_PER_DOLLAR, format_dollars, parse_dollars};
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::logs::v1::logs_service_client::LogsServiceClient;
use opentelemetry_proto::tonic::logs::v1::{ResourceLogs, ScopeLogs};
use rsa::pkcs1::EncodeRsaPrivateKey;
use serde_json::{Value, json};

type Error = Box<dyn std::error::Error + Send + Sync>;
type Result<T> = std::result::Result<T, Error>;

/// The token issuer and audience the gateway configurations in `bench/` trust.
const ISSUER: &str = "ledger-bench";
const AUDIENCE: &str = "ledger-bench-gateway";

/// The model the gateway configurations price at $1 per million input tokens and $2 per million
/// output tokens, so each request costs 500 x $1/M + 250 x $2/M = $0.001.
const MODEL: &str = "bench-model";
const INPUT_TOKENS: u64 = 500;
const OUTPUT_TOKENS: u64 = 250;
const COST_PER_REQUEST_NANOS: i64 = 1_000_000;

/// The limit of every budget in the throughput runs: large enough never to be reached.
const UNREACHABLE_LIMIT_NANOS: i64 = 1_000_000 * NANOS_PER_DOLLAR;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let mut arguments = std::env::args().skip(1);
    let command = arguments.next().unwrap_or_default();
    let options = match Options::parse(arguments) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("ledger-bench: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let outcome = match command.as_str() {
        "keys" => keys(&options),
        "model" => model(&options).await,
        "setup" => setup(&options).await,
        "load" => load(&options).await,
        "overspend" => overspend(&options).await,
        "verify" => verify(&options).await,
        "duplicates" => duplicates(&options).await,
        _ => Err(format!(
            "unknown command {command:?}; expected keys, model, setup, load, overspend, verify, or duplicates"
        )
        .into()),
    };
    match outcome {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ledger-bench {command}: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// `--name value` options.
struct Options(HashMap<String, String>);

impl Options {
    fn parse(arguments: impl Iterator<Item = String>) -> Result<Self> {
        let mut options = HashMap::new();
        let mut arguments = arguments.peekable();
        while let Some(name) = arguments.next() {
            let name = name
                .strip_prefix("--")
                .ok_or_else(|| format!("expected an option, got {name:?}"))?
                .to_owned();
            let value = arguments
                .next()
                .ok_or_else(|| format!("--{name} needs a value"))?;
            options.insert(name, value);
        }
        Ok(Self(options))
    }

    fn text(&self, name: &str, default: &str) -> String {
        self.0
            .get(name)
            .cloned()
            .unwrap_or_else(|| default.to_owned())
    }

    fn number<T: std::str::FromStr>(&self, name: &str, default: T) -> Result<T> {
        match self.0.get(name) {
            None => Ok(default),
            Some(text) => text
                .parse()
                .map_err(|_| format!("--{name} is not a valid number: {text:?}").into()),
        }
    }

    fn database_url(&self) -> String {
        self.text("database", "postgres://ledger@postgres:5432/ledger")
    }

    fn gateways(&self) -> Vec<String> {
        self.text("gateways", "http://gw1:3000,http://gw2:3000")
            .split(',')
            .map(str::to_owned)
            .collect()
    }

    fn keys_dir(&self) -> PathBuf {
        PathBuf::from(self.text("keys", "/keys"))
    }

    fn population(&self) -> Result<Population> {
        Ok(Population {
            users: self.number("users", 1_000)?,
            teams: self.number("teams", 50)?,
            orgs: self.number("orgs", 5)?,
        })
    }
}

// ----------------------------------------------------------------------------------------------
// Keys and tokens

fn keys(options: &Options) -> Result<()> {
    let dir = options.keys_dir();
    std::fs::create_dir_all(&dir)?;
    let private = rsa::PrivateKey::new(&mut getrandom::SysRng, 2048)?;
    let der = private.to_pkcs1_der()?;
    let encoding = EncodingKey::from_rsa_der(der.as_bytes());
    let mut public = Jwk::from_encoding_key(&encoding, Algorithm::RS256)?;
    public.common.key_id = Some("bench".to_owned());
    public.common.public_key_use = Some(PublicKeyUse::Signature);
    std::fs::write(
        dir.join("jwks.json"),
        serde_json::to_vec(&JwkSet { keys: vec![public] })?,
    )?;
    // A key that exists only for this benchmark; it signs tokens for fake users and nothing else.
    std::fs::write(dir.join("signing-key.der"), der.as_bytes())?;
    println!("wrote jwks.json and signing-key.der to {}", dir.display());
    Ok(())
}

struct Signer(EncodingKey);

impl Signer {
    fn load(dir: &Path) -> Result<Self> {
        Ok(Self(EncodingKey::from_rsa_der(&std::fs::read(
            dir.join("signing-key.der"),
        )?)))
    }

    /// An access token for `user`, a member of `team` in `org`, valid for a day.
    fn token(&self, user: &str, team: &str, org: &str) -> Result<String> {
        let now = unix_seconds(SystemTime::now());
        let mut header = Header::new(Algorithm::RS256);
        header.typ = Some("at+jwt".to_owned());
        header.kid = Some("bench".to_owned());
        let claims = json!({
            "iss": ISSUER, "aud": AUDIENCE, "sub": user, "team": team, "org": org,
            "iat": now, "nbf": now, "exp": now + 86_400,
        });
        Ok(jsonwebtoken::encode(&header, &claims, &self.0)?)
    }
}

/// The benchmark's users: user `i` is in team `i % teams`, and team `t` in org `t % orgs`.
#[derive(Clone, Copy)]
struct Population {
    users: usize,
    teams: usize,
    orgs: usize,
}

impl Population {
    fn member(&self, user: usize) -> (String, String, String) {
        let team = user % self.teams;
        (
            format!("user-{user}"),
            format!("team-{team}"),
            format!("org-{}", team % self.orgs),
        )
    }
}

// ----------------------------------------------------------------------------------------------
// The fake model server

async fn model(options: &Options) -> Result<()> {
    let delay = Duration::from_millis(options.number("delay-ms", 0)?);
    let listener = tokio::net::TcpListener::bind(options.text("listen", "0.0.0.0:8080")).await?;
    let app = Router::new().fallback(move |headers: HeaderMap| answer(headers, delay));
    axum::serve(listener, app).await?;
    Ok(())
}

async fn answer(headers: HeaderMap, delay: Duration) -> impl IntoResponse {
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    let body = json!({
        "id": "chatcmpl-bench", "object": "chat.completion", "created": 0, "model": MODEL,
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"},
                     "finish_reason": "stop"}],
        "usage": {"prompt_tokens": INPUT_TOKENS, "completion_tokens": OUTPUT_TOKENS,
                  "total_tokens": INPUT_TOKENS + OUTPUT_TOKENS},
    });
    let mut reply_headers = HeaderMap::new();
    reply_headers.insert("content-type", HeaderValue::from_static("application/json"));
    // Echo the id so the load generator knows which request each answer belongs to.
    if let Some(id) = headers.get(REQUEST_ID_HEADER) {
        reply_headers.insert(REQUEST_ID_HEADER, id.clone());
    }
    (StatusCode::OK, reply_headers, body.to_string())
}

// ----------------------------------------------------------------------------------------------
// Database helpers

async fn database(options: &Options) -> Result<tokio_postgres::Client> {
    let (client, connection) =
        tokio_postgres::connect(&options.database_url(), tokio_postgres::NoTls).await?;
    tokio::spawn(async move {
        if let Err(error) = connection.await {
            eprintln!("database connection ended: {error}");
        }
    });
    Ok(client)
}

async fn setup(options: &Options) -> Result<()> {
    let client = database(options).await?;
    client
        .batch_execute("TRUNCATE budgets, budget_usage, audit_log, charges RESTART IDENTITY")
        .await?;
    let population = options.population()?;
    let mut kinds = Vec::new();
    let mut ids = Vec::new();
    for user in 0..population.users {
        kinds.push("user");
        ids.push(format!("{ISSUER}#user-{user}"));
    }
    for team in 0..population.teams {
        kinds.push("team");
        ids.push(format!("team-{team}"));
    }
    for org in 0..population.orgs {
        kinds.push("org");
        ids.push(format!("org-{org}"));
    }
    let inserted = client
        .execute(
            "INSERT INTO budgets (owner_kind, owner_id, period_kind, limit_nanos)
             SELECT kind, id, period, $3 FROM unnest($1::text[], $2::text[]) AS o(kind, id)
             CROSS JOIN (VALUES ('hour'), ('week')) AS p(period)",
            &[&kinds, &ids, &UNREACHABLE_LIMIT_NANOS],
        )
        .await?;
    // Only the budgets have rows yet. Analyzing the empty usage table too would record it as
    // empty, and Postgres then plans the check's usage lookup as a sequential scan, which stays
    // in use until the next automatic analysis and triples Postgres's CPU use.
    client.batch_execute("ANALYZE budgets").await?;
    println!("created {inserted} budgets (an hourly and a weekly one per user, team, and org)");
    Ok(())
}

// ----------------------------------------------------------------------------------------------
// Load

/// One finished request.
#[derive(Clone)]
struct Outcome {
    /// HTTP status, or 0 when no answer arrived.
    status: u16,
    latency: Duration,
    finished_at: SystemTime,
    request_id: Option<String>,
}

fn http_client(concurrency: usize) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .pool_max_idle_per_host(concurrency)
        .build()?)
}

const CHAT_BODY: &str = r#"{"model":"bench-model","messages":[{"role":"user","content":"Hello"}]}"#;

async fn send(client: &reqwest::Client, url: &str, token: &str) -> Outcome {
    let started = Instant::now();
    let reply = client
        .post(url)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(CHAT_BODY)
        .send()
        .await;
    let (status, request_id) = match reply {
        Ok(reply) => {
            let status = reply.status().as_u16();
            let request_id = reply
                .headers()
                .get(REQUEST_ID_HEADER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            // Read the whole body so the connection can be reused.
            match reply.bytes().await {
                Ok(_) => (status, request_id),
                Err(_) => (0, None),
            }
        }
        Err(_) => (0, None),
    };
    Outcome {
        status,
        latency: started.elapsed(),
        finished_at: SystemTime::now(),
        request_id,
    }
}

/// A small fast random number generator (xorshift64*), seeded from the operating system. Used
/// only to spread requests over users.
struct Random(u64);

impl Random {
    fn new() -> Result<Self> {
        let mut seed = [0_u8; 8];
        getrandom::fill(&mut seed).map_err(|error| error.to_string())?;
        Ok(Self(u64::from_le_bytes(seed) | 1))
    }

    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) % bound as u64) as usize
    }
}

async fn wait_for_gateways(client: &reqwest::Client, gateways: &[String]) -> Result<()> {
    for gateway in gateways {
        let ready = gateway.replace(":3000", ":15021") + "/healthz/ready";
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Ok(reply) = client.get(&ready).send().await
                && reply.status().is_success()
            {
                break;
            }
            if Instant::now() > deadline {
                return Err(format!("{gateway} did not become ready").into());
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    Ok(())
}

async fn load(options: &Options) -> Result<()> {
    let label = options.text("label", "load");
    let concurrency: usize = options.number("concurrency", 16)?;
    let duration = Duration::from_secs(options.number("duration-secs", 30)?);
    let warmup = Duration::from_secs(options.number("warmup-secs", 5)?);
    let bucket = Duration::from_millis(options.number("bucket-ms", 1_000)?);
    let population = options.population()?;
    let gateways = options.gateways();
    let client = http_client(concurrency)?;
    wait_for_gateways(&client, &gateways).await?;

    let signer = Signer::load(&options.keys_dir())?;
    let tokens: Arc<Vec<String>> = Arc::new(
        (0..population.users)
            .map(|user| {
                let (name, team, org) = population.member(user);
                signer.token(&name, &team, &org)
            })
            .collect::<Result<_>>()?,
    );
    let urls: Arc<Vec<String>> = Arc::new(
        gateways
            .iter()
            .map(|gateway| format!("{gateway}/v1/chat/completions"))
            .collect(),
    );

    let warmup_end = Instant::now() + warmup;
    let end = warmup_end + duration;
    let mut workers = Vec::with_capacity(concurrency);
    for worker in 0..concurrency {
        let client = client.clone();
        let tokens = tokens.clone();
        let urls = urls.clone();
        workers.push(tokio::spawn(async move {
            let mut random = Random::new()?;
            let mut outcomes = Vec::new();
            let url = &urls[worker % urls.len()];
            while Instant::now() < end {
                let token = &tokens[random.below(tokens.len())];
                let outcome = send(&client, url, token).await;
                if Instant::now() >= warmup_end {
                    outcomes.push(outcome);
                }
            }
            Ok::<_, Error>(outcomes)
        }));
    }
    let started_at = SystemTime::now()
        .checked_add(warmup_end.saturating_duration_since(Instant::now()))
        .unwrap_or_else(SystemTime::now);
    let mut outcomes = Vec::new();
    for worker in workers {
        outcomes.extend(worker.await??);
    }
    let report = summarize(&label, concurrency, duration, started_at, bucket, &outcomes);
    println!("{}", serde_json::to_string_pretty(&report)?);
    write_result(options, &label, &report)?;
    if let Some(path) = options.0.get("ids-out") {
        let ids: Vec<&str> = outcomes
            .iter()
            .filter(|outcome| outcome.status == 200)
            .filter_map(|outcome| outcome.request_id.as_deref())
            .collect();
        std::fs::write(path, ids.join("\n"))?;
    }
    Ok(())
}

fn write_result(options: &Options, label: &str, report: &Value) -> Result<()> {
    let dir = PathBuf::from(options.text("results", "/results"));
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        dir.join(format!("{label}.json")),
        serde_json::to_vec_pretty(report)?,
    )?;
    Ok(())
}

fn summarize(
    label: &str,
    concurrency: usize,
    duration: Duration,
    started_at: SystemTime,
    bucket: Duration,
    outcomes: &[Outcome],
) -> Value {
    let mut statuses: HashMap<u16, u64> = HashMap::new();
    for outcome in outcomes {
        *statuses.entry(outcome.status).or_default() += 1;
    }
    let mut ok: Vec<Duration> = outcomes
        .iter()
        .filter(|outcome| outcome.status == 200)
        .map(|outcome| outcome.latency)
        .collect();
    ok.sort();
    let mut timeline: Vec<HashMap<u16, u64>> = Vec::new();
    for outcome in outcomes {
        let offset = outcome
            .finished_at
            .duration_since(started_at)
            .unwrap_or_default();
        let index = (offset.as_millis() / bucket.as_millis().max(1)) as usize;
        if timeline.len() <= index {
            timeline.resize(index + 1, HashMap::new());
        }
        *timeline[index].entry(outcome.status).or_default() += 1;
    }
    json!({
        "label": label,
        "concurrency": concurrency,
        "duration_secs": duration.as_secs_f64(),
        "started_at_unix_ms": started_at.duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
        "requests": outcomes.len(),
        "ok_per_second": ok.len() as f64 / duration.as_secs_f64(),
        "statuses": statuses.iter().map(|(status, count)| (status.to_string(), json!(count))).collect::<serde_json::Map<_, _>>(),
        "ok_latency_ms": {
            "p50": percentile_ms(&ok, 0.50),
            "p90": percentile_ms(&ok, 0.90),
            "p99": percentile_ms(&ok, 0.99),
            "p99.9": percentile_ms(&ok, 0.999),
            "max": ok.last().map(|latency| latency.as_secs_f64() * 1e3),
        },
        "timeline_bucket_ms": bucket.as_millis() as u64,
        "timeline": timeline.iter().map(|counts| counts.iter().map(|(status, count)| (status.to_string(), json!(count))).collect::<serde_json::Map<_, _>>()).collect::<Vec<_>>(),
    })
}

fn percentile_ms(sorted: &[Duration], quantile: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let index = ((sorted.len() as f64 * quantile).ceil() as usize).clamp(1, sorted.len()) - 1;
    Some((sorted[index].as_secs_f64() * 1e6).round() / 1e3)
}

fn unix_seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn unix_micros(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as i64
}

// ----------------------------------------------------------------------------------------------
// Overspend

async fn overspend(options: &Options) -> Result<()> {
    let label = options.text("label", "overspend");
    let runs: usize = options.number("runs", 5)?;
    let concurrency: usize = options.number("concurrency", 50)?;
    let limit_nanos = parse_dollars(&options.text("limit", "0.05"))?;
    let gateways = options.gateways();
    let client = http_client(concurrency)?;
    wait_for_gateways(&client, &gateways).await?;
    let database = database(options).await?;
    let signer = Signer::load(&options.keys_dir())?;
    let urls: Vec<String> = gateways
        .iter()
        .map(|gateway| format!("{gateway}/v1/chat/completions"))
        .collect();

    let mut results = Vec::new();
    for run in 0..runs {
        avoid_hour_boundary().await;
        let subject = format!("overspend-{}-{run}", unix_seconds(SystemTime::now()));
        let user = format!("{ISSUER}#{subject}");
        database
            .execute(
                "INSERT INTO budgets (owner_kind, owner_id, period_kind, limit_nanos)
                 VALUES ('user', $1, 'hour', $2), ('user', $1, 'week', $3)",
                &[&user, &limit_nanos, &UNREACHABLE_LIMIT_NANOS],
            )
            .await?;
        let token = Arc::new(signer.token(&subject, "overspend-team", "overspend-org")?);
        let started = Instant::now();
        let mut workers = Vec::new();
        for worker in 0..concurrency {
            let client = client.clone();
            let token = token.clone();
            let url = urls[worker % urls.len()].clone();
            workers.push(tokio::spawn(async move {
                let mut outcomes = Vec::new();
                // Each worker stops at its first budget refusal: charges only grow, so every
                // later request would be refused too.
                while started.elapsed() < Duration::from_secs(120) {
                    let outcome = send(&client, &url, &token).await;
                    let status = outcome.status;
                    outcomes.push(outcome);
                    if status == 429 {
                        break;
                    }
                }
                outcomes
            }));
        }
        let mut outcomes = Vec::new();
        for worker in workers {
            outcomes.extend(worker.await?);
        }
        let finished: HashMap<String, SystemTime> = outcomes
            .iter()
            .filter(|outcome| outcome.status == 200)
            .filter_map(|outcome| Some((outcome.request_id.clone()?, outcome.finished_at)))
            .collect();
        let answered = outcomes
            .iter()
            .filter(|outcome| outcome.status == 200)
            .count();
        let refused = outcomes
            .iter()
            .filter(|outcome| outcome.status == 429)
            .count();
        let other = outcomes.len() - answered - refused;
        let charged = settle(&database, &user, answered as i64).await?;

        // Every charge of this user, oldest batch first. A batch is one transaction; `now()`
        // gives all its rows the same time, the moment the transaction began.
        let rows = database
            .query(
                "SELECT c.request_id, c.cost_nanos,
                        (extract(epoch FROM c.charged_at) * 1e6)::bigint
                 FROM charges c
                 JOIN audit_log a ON a.request_id = c.request_id AND a.stage = 'route'
                 WHERE a.user_id = $1
                 ORDER BY c.charged_at",
                &[&user],
            )
            .await?;
        let mut cumulative = 0_i64;
        let mut crossing: Option<i64> = None;
        let mut spent_before_crossing = 0_i64;
        let mut batch_times = Vec::new();
        for row in &rows {
            let cost: i64 = row.get(1);
            let at: i64 = row.get(2);
            if batch_times.last() != Some(&at) {
                batch_times.push(at);
            }
            if crossing.is_none() && cumulative + cost >= limit_nanos {
                crossing = Some(at);
            }
            cumulative += cost;
        }
        let total_nanos = cumulative;
        let mut uncharged_at_crossing = 0_i64;
        let mut uncharged_count = 0_u64;
        let mut finished_but_unreported = 0_u64;
        let mut report_delays_ms = Vec::new();
        if let Some(crossing) = crossing {
            for row in &rows {
                let id: String = row.get(0);
                let cost: i64 = row.get(1);
                let at: i64 = row.get(2);
                if at < crossing {
                    spent_before_crossing += cost;
                } else {
                    uncharged_at_crossing += cost;
                    uncharged_count += 1;
                    if finished
                        .get(&id)
                        .is_some_and(|done| unix_micros(*done) < crossing)
                    {
                        finished_but_unreported += 1;
                    }
                }
            }
        }
        for row in &rows {
            let id: String = row.get(0);
            let at: i64 = row.get(2);
            if let Some(done) = finished.get(&id) {
                report_delays_ms.push((at - unix_micros(*done)) as f64 / 1e3);
            }
        }
        report_delays_ms.sort_by(f64::total_cmp);
        let allows_after_crossing: i64 = match crossing {
            None => 0,
            Some(crossing) => database
                .query_one(
                    "SELECT count(*) FROM audit_log
                     WHERE user_id = $1 AND stage = 'backend' AND allowed
                       AND recorded_at > to_timestamp($2::float8 / 1e6) + interval '100 milliseconds'",
                    &[&user, &(crossing as f64)],
                )
                .await?
                .get(0),
        };
        let spent: i64 = database
            .query_one(
                "SELECT coalesce(sum(u.spent_nanos), 0)::bigint FROM budget_usage u
                 JOIN budgets b ON b.id = u.budget_id
                 WHERE b.owner_kind = 'user' AND b.owner_id = $1 AND b.period_kind = 'hour'",
                &[&user],
            )
            .await?
            .get(0);
        let overspend = spent - limit_nanos;
        let result = json!({
            "run": run,
            "answered": answered,
            "refused_429": refused,
            "other_outcomes": other,
            "charged": charged,
            "limit": format_dollars(limit_nanos),
            "spent": format_dollars(spent),
            "ledger_total_equals_spent": total_nanos == spent,
            "overspend": format_dollars(overspend),
            "overspend_requests": overspend as f64 / COST_PER_REQUEST_NANOS as f64,
            "spent_before_crossing": format_dollars(spent_before_crossing),
            "uncharged_at_crossing": format_dollars(uncharged_at_crossing),
            "uncharged_requests_at_crossing": uncharged_count,
            "of_which_finished_but_unreported": finished_but_unreported,
            "of_which_still_running": uncharged_count - finished_but_unreported,
            "overspend_within_bound": overspend <= uncharged_at_crossing,
            "allows_starting_100ms_after_crossing": allows_after_crossing,
            "charge_batches": batch_times.len(),
            "report_delay_ms": {
                "p50": quantile(&report_delays_ms, 0.5),
                "max": report_delays_ms.last(),
            },
        });
        println!("{}", serde_json::to_string(&result)?);
        results.push(result);
    }
    let report = json!({"label": label, "concurrency": concurrency, "runs": results});
    write_result(options, &label, &report)?;
    Ok(())
}

fn quantile(sorted: &[f64], quantile: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let index = ((sorted.len() as f64 * quantile).ceil() as usize).clamp(1, sorted.len()) - 1;
    Some(sorted[index])
}

/// Waits until the current hour has more than two minutes left, so one overspend run does not
/// straddle two hourly periods.
async fn avoid_hour_boundary() {
    let into_hour = unix_seconds(SystemTime::now()) % 3_600;
    if into_hour > 3_600 - 120 {
        tokio::time::sleep(Duration::from_secs(3_600 - into_hour + 2)).await;
    }
}

/// Waits until `expected` requests of `user` are charged, or until the count has not changed
/// for 15 seconds (at most 2 minutes), and returns the count.
async fn settle(database: &tokio_postgres::Client, user: &str, expected: i64) -> Result<i64> {
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut last = -1;
    let mut unchanged_since = Instant::now();
    loop {
        let count: i64 = database
            .query_one(
                "SELECT count(*) FROM charges c
                 JOIN audit_log a ON a.request_id = c.request_id AND a.stage = 'route'
                 WHERE a.user_id = $1",
                &[&user],
            )
            .await?
            .get(0);
        if count >= expected {
            return Ok(count);
        }
        if count != last {
            last = count;
            unchanged_since = Instant::now();
        }
        if unchanged_since.elapsed() > Duration::from_secs(15) || Instant::now() > deadline {
            return Ok(count);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

// ----------------------------------------------------------------------------------------------
// Verification after a run

async fn verify(options: &Options) -> Result<()> {
    let label = options.text("label", "verify");
    let ids_path = options.text("ids", "/results/ids.txt");
    let answered: Vec<String> = std::fs::read_to_string(&ids_path)?
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    let database = database(options).await?;

    // Wait for charges to stop arriving: a collector may still be retrying.
    let deadline = Instant::now() + Duration::from_secs(options.number("settle-secs", 120)?);
    let mut last = -1_i64;
    let mut unchanged_since = Instant::now();
    let charges = loop {
        let count: i64 = database
            .query_one("SELECT count(*) FROM charges", &[])
            .await?
            .get(0);
        if count != last {
            last = count;
            unchanged_since = Instant::now();
        }
        if unchanged_since.elapsed() > Duration::from_secs(15) || Instant::now() > deadline {
            break count;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    };

    // Compared in memory: Postgres has no index for backend records by request id, and a
    // lookup per answered request would scan the audit log each time.
    let ids = |sql: &'static str| {
        let database = &database;
        async move {
            Ok::<HashSet<String>, Error>(
                database
                    .query(sql, &[])
                    .await?
                    .iter()
                    .map(|row| row.get(0))
                    .collect(),
            )
        }
    };
    let route_allowed =
        ids("SELECT request_id FROM audit_log WHERE stage = 'route' AND allowed").await?;
    let backend_allowed =
        ids("SELECT request_id FROM audit_log WHERE stage = 'backend' AND allowed").await?;
    let charged = ids("SELECT request_id FROM charges").await?;
    let missing = |set: &HashSet<String>| answered.iter().filter(|id| !set.contains(*id)).count();
    let without_route_record = missing(&route_allowed);
    let without_backend_record = missing(&backend_allowed);
    let without_charge = missing(&charged);

    // Recompute every running total from the charges with Postgres's own date functions, which
    // also cross-checks the period arithmetic.
    let mismatched: i64 = database
        .query_one(
            "WITH charged AS (
               SELECT c.cost_nanos, c.started_at, a.user_id, a.team_id, a.org_id
               FROM charges c JOIN audit_log a ON a.request_id = c.request_id AND a.stage = 'route'
             ),
             owners AS (
               SELECT 'user' AS kind, user_id AS id, cost_nanos, started_at FROM charged
               UNION ALL SELECT 'team', team_id, cost_nanos, started_at FROM charged
               UNION ALL SELECT 'org', org_id, cost_nanos, started_at FROM charged
             ),
             expected AS (
               SELECT b.id AS budget_id,
                      date_trunc(b.period_kind, o.started_at AT TIME ZONE 'UTC') AT TIME ZONE 'UTC'
                        AS period_start,
                      sum(o.cost_nanos)::bigint AS spent
               FROM owners o JOIN budgets b ON b.owner_kind = o.kind AND b.owner_id = o.id
               WHERE b.period_kind IN ('hour', 'day', 'week', 'month')
               GROUP BY 1, 2
             )
             SELECT count(*) FROM expected e
             FULL JOIN budget_usage u USING (budget_id, period_start)
             WHERE e.spent IS DISTINCT FROM u.spent_nanos",
            &[],
        )
        .await?
        .get(0);
    let ledger_total: i64 = database
        .query_one(
            "SELECT coalesce(sum(cost_nanos), 0)::bigint FROM charges",
            &[],
        )
        .await?
        .get(0);
    let metric_total = gateway_cost_metric(options).await?;
    let stats = ledger_stats(options).await?;
    let report = json!({
        "label": label,
        "answered": answered.len(),
        "answered_without_route_audit_record": without_route_record,
        "answered_without_backend_audit_record": without_backend_record,
        "answered_without_charge": without_charge,
        "charges": charges,
        "running_totals_not_matching_charges": mismatched,
        "ledger_total": format_dollars(ledger_total),
        "gateway_cost_metric_total": metric_total,
        "ledger_stats": stats,
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    write_result(options, &label, &report)?;
    Ok(())
}

/// The sum of agentgateway's cost counter over both gateways, in dollars as text.
async fn gateway_cost_metric(options: &Options) -> Result<String> {
    let client = http_client(2)?;
    let mut total = 0.0_f64;
    for gateway in options.gateways() {
        let url = gateway.replace(":3000", ":15020") + "/metrics";
        let text = client.get(&url).send().await?.text().await?;
        for line in text.lines() {
            if line.starts_with("agentgateway_gen_ai_client_cost_usd_total")
                && let Some(value) = line.rsplit(' ').next()
            {
                total += value.parse::<f64>().unwrap_or(0.0);
            }
        }
    }
    Ok(format!("${total:.6}"))
}

async fn ledger_stats(options: &Options) -> Result<Value> {
    let client = http_client(1)?;
    let url = options.text("ledger-stats", "http://ledger:9100/stats");
    Ok(client.get(&url).send().await?.json().await?)
}

// ----------------------------------------------------------------------------------------------
// Duplicate reports

async fn duplicates(options: &Options) -> Result<()> {
    let label = options.text("label", "duplicates");
    let sample: i64 = options.number("sample", 200)?;
    let database = database(options).await?;
    let picked = database
        .query(
            "SELECT request_id, cost_nanos FROM charges ORDER BY charged_at LIMIT $1",
            &[&sample],
        )
        .await?;
    if picked.is_empty() {
        return Err("no charges to send again; run some load first".into());
    }
    let before = totals(&database).await?;
    let stats_before = ledger_stats(options).await?;

    // Each picked report twice in one export, the same export sent three times, and one report
    // for a request the ledger never saw.
    let mut records = Vec::new();
    for row in &picked {
        let id: String = row.get(0);
        let cost: i64 = row.get(1);
        let cost = format!("{}.{:09}", cost / NANOS_PER_DOLLAR, cost % NANOS_PER_DOLLAR);
        records.push(record(Some(&id), Some(&cost)));
        records.push(record(Some(&id), Some(&cost)));
    }
    // Well formed, but never handed out.
    records.push(record(
        Some("ffffffffffffffffffffffffffffffff"),
        Some("0.001"),
    ));
    let export = ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            scope_logs: vec![ScopeLogs {
                log_records: records,
                ..Default::default()
            }],
            ..Default::default()
        }],
    };
    let mut client = LogsServiceClient::connect(options.text("otlp", "http://ledger:4317")).await?;
    for _ in 0..3 {
        client.export(export.clone()).await?;
    }
    let after = totals(&database).await?;
    let stats_after = ledger_stats(options).await?;
    let counter = |stats: &Value, name: &str| stats[name].as_u64().unwrap_or(0);
    let report = json!({
        "label": label,
        "reports_sent_again": picked.len() * 2 * 3 + 3,
        "charges_before": before.0,
        "charges_after": after.0,
        "spent_before": format_dollars(before.1),
        "spent_after": format_dollars(after.1),
        "nothing_charged_twice": before == after,
        "counted_as_duplicate": counter(&stats_after, "reports_duplicate") - counter(&stats_before, "reports_duplicate"),
        "counted_as_unmatched": counter(&stats_after, "reports_unmatched") - counter(&stats_before, "reports_unmatched"),
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    write_result(options, &label, &report)?;
    if before != after {
        return Err("sending reports again changed the ledger".into());
    }
    Ok(())
}

/// The number of charges and the sum of every running total.
async fn totals(database: &tokio_postgres::Client) -> Result<(i64, i64)> {
    let row = database
        .query_one(
            "SELECT (SELECT count(*) FROM charges),
                    (SELECT coalesce(sum(spent_nanos), 0)::bigint FROM budget_usage)",
            &[],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}
