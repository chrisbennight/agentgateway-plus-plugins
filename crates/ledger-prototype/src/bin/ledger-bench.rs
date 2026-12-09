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
//! - `probe`: exit successfully if a URL answers with success (the ledger's health check).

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
        "probe" => probe(&options).await,
        _ => Err(format!(
            "unknown command {command:?}; expected keys, model, setup, load, overspend, verify, duplicates, or probe"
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

/// Exits successfully if `--url` answers with a success status; used as a container health check.
async fn probe(options: &Options) -> Result<()> {
    let url = options.text("url", "http://127.0.0.1:9100/ready");
    let reply = http_client(1)?.get(&url).send().await?;
    if reply.status().is_success() {
        Ok(())
    } else {
        Err(format!("{url} answered {}", reply.status()).into())
    }
}

/// Waits until the ledger reports ready, which it does only once its schema is applied.
async fn wait_for_ledger(options: &Options) -> Result<()> {
    let url = options.text("ledger-ready", "http://ledger:9100/ready");
    let client = http_client(1)?;
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if let Ok(reply) = client.get(&url).send().await
            && reply.status().is_success()
        {
            return Ok(());
        }
        if Instant::now() > deadline {
            return Err(format!("the ledger at {url} did not become ready").into());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn setup(options: &Options) -> Result<()> {
    wait_for_ledger(options).await?;
    let client = database(options).await?;
    client
        .batch_execute(
            "TRUNCATE budgets, budget_usage, audit_log, charges, charge_batches RESTART IDENTITY",
        )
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

/// Written in place of the request id of an answer that did not carry one.
const MISSING_ID: &str = "answered-without-request-id";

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
        // An answer without the echoed id is written as a line that is not an id, so the
        // verification counts it as a failure instead of losing it.
        let ids: Vec<&str> = outcomes
            .iter()
            .filter(|outcome| outcome.status == 200)
            .map(|outcome| outcome.request_id.as_deref().unwrap_or(MISSING_ID))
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
    let mut failed_runs = 0;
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

        let charge_rows = database
            .query(
                "SELECT c.request_id, c.cost_nanos, c.batch_id,
                        (extract(epoch FROM b.commit_after) * 1e6)::bigint,
                        (extract(epoch FROM b.committed_by) * 1e6)::bigint
                 FROM charges c
                 JOIN charge_batches b ON b.id = c.batch_id
                 JOIN audit_log a
                   ON a.request_id = c.request_id AND a.stage = 'route' AND a.allowed
                 WHERE a.user_id = $1",
                &[&user],
            )
            .await?;
        let charges: Vec<ChargeRow> = charge_rows
            .iter()
            .map(|row| ChargeRow {
                request_id: row.get(0),
                cost_nanos: row.get(1),
                batch_id: row.get(2),
                commit_after: row.get(3),
                committed_by: row.get(4),
            })
            .collect();
        let decision_rows = database
            .query(
                "SELECT request_id, allowed,
                        (extract(epoch FROM budgets_read_from) * 1e6)::bigint,
                        (extract(epoch FROM budgets_read_until) * 1e6)::bigint,
                        stage = 'backend'
                 FROM audit_log WHERE user_id = $1",
                &[&user],
            )
            .await?;
        let decisions: Vec<Decision> = decision_rows
            .iter()
            .map(|row| Decision {
                request_id: row.get(0),
                allowed: row.get(1),
                read_from: row.get(2),
                read_until: row.get(3),
                backend: row.get(4),
            })
            .collect();
        let spent: i64 = database
            .query_one(
                "SELECT coalesce(sum(u.spent_nanos), 0)::bigint FROM budget_usage u
                 JOIN budgets b ON b.id = u.budget_id
                 WHERE b.owner_kind = 'user' AND b.owner_id = $1 AND b.period_kind = 'hour'",
                &[&user],
            )
            .await?
            .get(0);
        let finished_micros: HashMap<String, i64> = finished
            .iter()
            .map(|(id, time)| (id.clone(), unix_micros(*time)))
            .collect();
        let mut analysis = analyse(limit_nanos, spent, &charges, &decisions, &finished_micros);
        analysis.answered_without_request_id = (answered - finished.len()) as u64;
        let result = json!({
            "run": run,
            "answered": answered,
            "refused_429": refused,
            "other_outcomes": other,
            "charged": charged,
            "analysis": analysis.to_json(),
        });
        if !analysis.holds() {
            failed_runs += 1;
        }
        println!("{}", serde_json::to_string(&result)?);
        results.push(result);
    }
    let report = json!({"label": label, "concurrency": concurrency, "runs": results});
    write_result(options, &label, &report)?;
    if failed_runs > 0 {
        return Err(format!("{failed_runs} of {runs} runs failed the overspend bound").into());
    }
    Ok(())
}

/// One charge of the user under test, with its batch's commit window (microseconds since the
/// epoch on Postgres's clock).
struct ChargeRow {
    request_id: String,
    cost_nanos: i64,
    batch_id: i64,
    commit_after: i64,
    committed_by: Option<i64>,
}

/// One backend check decision for the user under test.
/// One check decision (either stage) for the user under test.
struct Decision {
    request_id: String,
    allowed: bool,
    read_from: Option<i64>,
    read_until: Option<i64>,
    /// A backend check, which admits a request to the model; route checks only refuse early.
    backend: bool,
}

/// How an allow relates to the commit of the charge that took spending past the limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Admission {
    /// The budget read ended before the commit began: it cannot have seen the charge.
    Before,
    /// The budget read overlapped the commit: it may have read the snapshot before it.
    Overlapping,
    /// The budget read began after the commit was known to be done: it saw the charge, so an
    /// allow is a failure of the check.
    After,
}

fn classify(
    read_from: i64,
    read_until: i64,
    commit_after: i64,
    committed_by: Option<i64>,
) -> Admission {
    if read_until < commit_after {
        Admission::Before
    } else if committed_by.is_some_and(|committed| read_from > committed) {
        Admission::After
    } else {
        Admission::Overlapping
    }
}

/// The overspend of one run compared with the design's bound.
///
/// - Overspend is the final spending of the user's hourly budget, read from its running totals,
///   minus its limit. Whether the limit was reached is judged from the same running totals.
///   (The charges are a separate source: they find the crossing batch.)
/// - The crossing batch is the first charge batch, in commit order, after which the charges of
///   this user reach the limit. Its commit happened between `commit_after` and `committed_by`.
/// - The bound is the eventual cost of the requests whose backend check allowed them before that
///   commit (their budget read ended before it began, or overlapped it) and that were not charged
///   by an earlier batch: requests still running or whose report had not arrived.
/// - An allow whose budget read began after the commit was done is a violation, and so is a
///   charge for a request with no backend allow. Either makes the run fail.
/// - The run also fails if it cannot be judged: the limit was never reached, overspend is
///   negative, the charges never cross the limit, the crossing commit's end time is missing, no
///   check refused the user after the crossing commit, or an answered request has no charge (or
///   no request id) when settling ends.
#[derive(Debug, Default, PartialEq)]
struct Analysis {
    limit_nanos: i64,
    spent_nanos: i64,
    reached_limit: bool,
    crossing_found: bool,
    refusals_after_crossing: u64,
    spent_before_crossing_nanos: i64,
    bound_nanos: i64,
    bound_requests: u64,
    bound_requests_finished_before_commit: u64,
    allows_before: u64,
    allows_overlapping: u64,
    /// How far the overlapping reads extended past the start of the commit, at most (ms).
    overlap_max_ms: f64,
    allows_after: u64,
    allows_without_read_time: u64,
    charged_without_allow: u64,
    allowed_never_charged: u64,
    answered_without_charge: u64,
    answered_without_request_id: u64,
    commit_end_known: bool,
    commit_window_ms: Option<f64>,
    report_delay_ms: Vec<f64>,
}

impl Analysis {
    fn overspend_nanos(&self) -> i64 {
        self.spent_nanos - self.limit_nanos
    }

    fn holds(&self) -> bool {
        self.reached_limit
            && self.overspend_nanos() >= 0
            && self.crossing_found
            && self.refusals_after_crossing > 0
            && self.commit_end_known
            && self.answered_without_charge == 0
            && self.answered_without_request_id == 0
            && self.allows_after == 0
            && self.charged_without_allow == 0
            && self.overspend_nanos() <= self.bound_nanos
    }

    fn to_json(&self) -> Value {
        json!({
            "limit": format_dollars(self.limit_nanos),
            "spent": format_dollars(self.spent_nanos),
            "reached_limit": self.reached_limit,
            "crossing_found_in_charges": self.crossing_found,
            "refusals_after_crossing": self.refusals_after_crossing,
            "overspend": format_dollars(self.overspend_nanos()),
            "overspend_requests": self.overspend_nanos() as f64 / COST_PER_REQUEST_NANOS as f64,
            "bound": format_dollars(self.bound_nanos),
            "bound_requests": self.bound_requests,
            "bound_requests_finished_before_commit": self.bound_requests_finished_before_commit,
            "spent_before_crossing": format_dollars(self.spent_before_crossing_nanos),
            "bound_holds": self.holds(),
            "allows_before_commit": self.allows_before,
            "allows_overlapping_commit": self.allows_overlapping,
            "overlap_max_ms": self.overlap_max_ms,
            "allows_after_commit": self.allows_after,
            "allows_without_read_time": self.allows_without_read_time,
            "charged_without_allow": self.charged_without_allow,
            "allowed_never_charged": self.allowed_never_charged,
            "answered_without_charge": self.answered_without_charge,
            "answered_without_request_id": self.answered_without_request_id,
            "crossing_commit_end_known": self.commit_end_known,
            "crossing_commit_window_ms": self.commit_window_ms,
            "report_delay_ms": {
                "p50": quantile(&self.report_delay_ms, 0.5),
                "max": self.report_delay_ms.last(),
            },
        })
    }
}

fn analyse(
    limit_nanos: i64,
    spent_nanos: i64,
    charges: &[ChargeRow],
    decisions: &[Decision],
    finished: &HashMap<String, i64>,
) -> Analysis {
    let mut analysis = Analysis {
        limit_nanos,
        spent_nanos,
        reached_limit: spent_nanos >= limit_nanos,
        ..Analysis::default()
    };
    // Batches in commit order. Batches charging the same user update the same running-total row,
    // so they commit one after another, in the order of their `commit_after`.
    let mut batches: Vec<(i64, i64, Option<i64>, i64)> = Vec::new();
    for charge in charges {
        match batches.iter_mut().find(|batch| batch.0 == charge.batch_id) {
            Some(batch) => batch.3 += charge.cost_nanos,
            None => batches.push((
                charge.batch_id,
                charge.commit_after,
                charge.committed_by,
                charge.cost_nanos,
            )),
        }
    }
    batches.sort_by_key(|batch| batch.1);
    let mut cumulative = 0;
    let mut crossing = None;
    let mut earlier_batches = HashSet::new();
    for (id, commit_after, committed_by, cost) in &batches {
        if cumulative + cost >= limit_nanos {
            crossing = Some((*commit_after, *committed_by));
            break;
        }
        cumulative += cost;
        earlier_batches.insert(*id);
    }
    analysis.spent_before_crossing_nanos = cumulative;
    let cost_of: HashMap<&str, (i64, i64)> = charges
        .iter()
        .map(|charge| {
            (
                charge.request_id.as_str(),
                (charge.cost_nanos, charge.batch_id),
            )
        })
        .collect();
    for charge in charges {
        if let Some(done) = finished.get(&charge.request_id) {
            analysis
                .report_delay_ms
                .push((charge.commit_after - done) as f64 / 1e3);
        }
    }
    analysis.report_delay_ms.sort_by(f64::total_cmp);

    // The earliest-reading allow of each request admitted it.
    let mut admitted: HashMap<&str, &Decision> = HashMap::new();
    for decision in decisions
        .iter()
        .filter(|decision| decision.allowed && decision.backend)
    {
        let entry = admitted.entry(&decision.request_id).or_insert(decision);
        if decision.read_until < entry.read_until {
            *entry = decision;
        }
    }
    analysis.charged_without_allow = charges
        .iter()
        .filter(|charge| !admitted.contains_key(charge.request_id.as_str()))
        .count() as u64;
    analysis.allowed_never_charged = admitted
        .keys()
        .filter(|id| !cost_of.contains_key(*id))
        .count() as u64;

    analysis.answered_without_charge = finished
        .keys()
        .filter(|id| !cost_of.contains_key(id.as_str()))
        .count() as u64;

    let Some((commit_after, committed_by)) = crossing else {
        return analysis;
    };
    analysis.crossing_found = true;
    analysis.commit_end_known = committed_by.is_some();
    // A refusal's snapshot was taken after the crossing commit, which itself came after
    // `commit_after`, so its read ended after that.
    analysis.refusals_after_crossing = decisions
        .iter()
        .filter(|decision| !decision.allowed)
        .filter(|decision| {
            decision
                .read_until
                .is_some_and(|until| until > commit_after)
        })
        .count() as u64;
    analysis.commit_window_ms = committed_by.map(|done| (done - commit_after) as f64 / 1e3);
    for (id, decision) in &admitted {
        let (Some(read_from), Some(read_until)) = (decision.read_from, decision.read_until) else {
            analysis.allows_without_read_time += 1;
            continue;
        };
        match classify(read_from, read_until, commit_after, committed_by) {
            Admission::Before => analysis.allows_before += 1,
            Admission::Overlapping => {
                analysis.allows_overlapping += 1;
                analysis.overlap_max_ms = analysis
                    .overlap_max_ms
                    .max((read_until - commit_after) as f64 / 1e3);
            }
            Admission::After => {
                analysis.allows_after += 1;
                continue;
            }
        }
        if let Some((cost, batch)) = cost_of.get(id)
            && !earlier_batches.contains(batch)
        {
            analysis.bound_nanos += cost;
            analysis.bound_requests += 1;
            if finished.get(*id).is_some_and(|done| *done < commit_after) {
                analysis.bound_requests_finished_before_commit += 1;
            }
        }
    }
    analysis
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
    let lines: Vec<String> = std::fs::read_to_string(&ids_path)?
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    let answered_without_request_id = lines.iter().filter(|line| *line == MISSING_ID).count();
    let answered: Vec<String> = lines
        .into_iter()
        .filter(|line| line != MISSING_ID)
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
        "answered": answered.len() + answered_without_request_id,
        "answered_without_request_id": answered_without_request_id,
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
            "SELECT request_id, cost_nanos FROM charges ORDER BY batch_id, request_id LIMIT $1",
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

#[cfg(test)]
mod tests {
    use super::*;

    fn charge(id: &str, batch_id: i64, commit_after: i64) -> ChargeRow {
        ChargeRow {
            request_id: id.to_owned(),
            cost_nanos: COST_PER_REQUEST_NANOS,
            batch_id,
            commit_after,
            committed_by: Some(commit_after + 5),
        }
    }

    fn allow(id: &str, read_from: i64, read_until: i64) -> Decision {
        Decision {
            request_id: id.to_owned(),
            allowed: true,
            read_from: Some(read_from),
            read_until: Some(read_until),
            backend: true,
        }
    }

    /// A route-check refusal that read the budgets after the crossing commit (at 200 to 205).
    fn refusal_after_crossing() -> Decision {
        Decision {
            request_id: "z".to_owned(),
            allowed: false,
            read_from: Some(210),
            read_until: Some(211),
            backend: false,
        }
    }

    /// Limit of two requests. Batch 1 (commit at 100) charges a; batch 2 (commit at 200) charges
    /// b and c and crosses the limit; d is charged later.
    fn charges() -> Vec<ChargeRow> {
        vec![
            charge("a", 1, 100),
            charge("b", 2, 200),
            charge("c", 2, 200),
            charge("d", 3, 300),
        ]
    }

    #[test]
    fn requests_admitted_before_the_crossing_commit_make_up_the_bound() {
        let decisions = holding_decisions();
        let analysis = analyse(
            2 * COST_PER_REQUEST_NANOS,
            4 * COST_PER_REQUEST_NANOS,
            &charges(),
            &decisions,
            &HashMap::new(),
        );
        assert!(analysis.reached_limit);
        assert_eq!(analysis.spent_before_crossing_nanos, COST_PER_REQUEST_NANOS);
        assert_eq!(analysis.bound_nanos, 3 * COST_PER_REQUEST_NANOS);
        assert_eq!(analysis.overspend_nanos(), 2 * COST_PER_REQUEST_NANOS);
        assert_eq!(analysis.allows_after, 0);
        assert!(analysis.holds());
    }

    #[test]
    fn an_allow_after_the_crossing_commit_fails_the_bound() {
        let decisions = [
            allow("a", 10, 11),
            allow("b", 20, 21),
            allow("c", 150, 151),
            // Read after the crossing batch was committed, and still allowed.
            allow("d", 210, 211),
        ];
        let analysis = analyse(
            2 * COST_PER_REQUEST_NANOS,
            4 * COST_PER_REQUEST_NANOS,
            &charges(),
            &decisions,
            &HashMap::new(),
        );
        assert_eq!(analysis.allows_after, 1);
        assert_eq!(analysis.bound_nanos, 2 * COST_PER_REQUEST_NANOS);
        // The amounts alone would still pass (the limit had a request's worth of room left), so
        // the late allow itself fails the run.
        assert!(!analysis.holds());
    }

    #[test]
    fn spending_beyond_the_charges_fails_the_bound() {
        let decisions = [
            allow("a", 10, 11),
            allow("b", 20, 21),
            allow("c", 150, 151),
            allow("d", 190, 199),
        ];
        // The running total says more was spent than these requests cost (a double charge).
        let analysis = analyse(
            2 * COST_PER_REQUEST_NANOS,
            6 * COST_PER_REQUEST_NANOS,
            &charges(),
            &decisions,
            &HashMap::new(),
        );
        assert!(!analysis.holds());
    }

    #[test]
    fn reads_overlapping_the_commit_are_counted_separately() {
        assert_eq!(classify(190, 199, 200, Some(205)), Admission::Before);
        assert_eq!(classify(198, 201, 200, Some(205)), Admission::Overlapping);
        assert_eq!(classify(204, 210, 200, Some(205)), Admission::Overlapping);
        assert_eq!(classify(206, 210, 200, Some(205)), Admission::After);
        // Without a known end of the commit, nothing can be shown to come after it.
        assert_eq!(classify(900, 901, 200, None), Admission::Overlapping);
    }

    fn holding_decisions() -> [Decision; 5] {
        [
            allow("a", 10, 11),
            allow("b", 20, 21),
            allow("c", 150, 151),
            allow("d", 190, 199),
            refusal_after_crossing(),
        ]
    }

    #[test]
    fn a_run_whose_running_total_stays_below_the_limit_fails_even_if_charges_cross() {
        // The charges add up to four requests, but the running total shows only one.
        let analysis = analyse(
            2 * COST_PER_REQUEST_NANOS,
            COST_PER_REQUEST_NANOS,
            &charges(),
            &holding_decisions(),
            &HashMap::new(),
        );
        assert!(analysis.crossing_found);
        assert!(!analysis.reached_limit);
        assert!(analysis.overspend_nanos() < 0);
        assert!(!analysis.holds());
    }

    #[test]
    fn a_run_with_no_refusal_after_the_crossing_fails() {
        let decisions = [
            allow("a", 10, 11),
            allow("b", 20, 21),
            allow("c", 150, 151),
            allow("d", 190, 199),
        ];
        let analysis = analyse(
            2 * COST_PER_REQUEST_NANOS,
            4 * COST_PER_REQUEST_NANOS,
            &charges(),
            &decisions,
            &HashMap::new(),
        );
        assert_eq!(analysis.refusals_after_crossing, 0);
        assert!(!analysis.holds());
    }

    #[test]
    fn a_run_that_never_reaches_the_limit_fails() {
        let analysis = analyse(
            10 * COST_PER_REQUEST_NANOS,
            4 * COST_PER_REQUEST_NANOS,
            &charges(),
            &holding_decisions(),
            &HashMap::new(),
        );
        assert!(!analysis.reached_limit);
        assert!(!analysis.holds());
    }

    #[test]
    fn a_run_whose_crossing_commit_end_is_missing_fails() {
        let mut charges = charges();
        for charge in charges.iter_mut().filter(|charge| charge.batch_id == 2) {
            charge.committed_by = None;
        }
        let analysis = analyse(
            2 * COST_PER_REQUEST_NANOS,
            4 * COST_PER_REQUEST_NANOS,
            &charges,
            &holding_decisions(),
            &HashMap::new(),
        );
        assert!(analysis.reached_limit);
        assert!(!analysis.commit_end_known);
        assert!(!analysis.holds());
    }

    #[test]
    fn an_answered_request_without_a_charge_fails() {
        let finished = HashMap::from([("a".to_owned(), 5), ("e".to_owned(), 6)]);
        let analysis = analyse(
            2 * COST_PER_REQUEST_NANOS,
            4 * COST_PER_REQUEST_NANOS,
            &charges(),
            &holding_decisions(),
            &finished,
        );
        assert_eq!(analysis.answered_without_charge, 1);
        assert!(!analysis.holds());
    }

    #[test]
    fn an_answer_without_a_request_id_fails() {
        let mut analysis = analyse(
            2 * COST_PER_REQUEST_NANOS,
            4 * COST_PER_REQUEST_NANOS,
            &charges(),
            &holding_decisions(),
            &HashMap::new(),
        );
        assert!(analysis.holds());
        analysis.answered_without_request_id = 1;
        assert!(!analysis.holds());
    }

    #[test]
    fn a_charge_without_an_allow_fails_the_bound() {
        let decisions = [allow("a", 10, 11), allow("b", 20, 21), allow("c", 150, 151)];
        let analysis = analyse(
            2 * COST_PER_REQUEST_NANOS,
            4 * COST_PER_REQUEST_NANOS,
            &charges(),
            &decisions,
            &HashMap::new(),
        );
        assert_eq!(analysis.charged_without_allow, 1);
        assert!(!analysis.holds());
    }
}
