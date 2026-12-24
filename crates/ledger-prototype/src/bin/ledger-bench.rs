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
//!   throughput, latency, and status codes over time. With `--credential api-key` each user signs
//!   in with an API key of the companion service, which `load` first writes into its database.
//! - `overspend`: drive one user past a small limit with concurrent requests and measure how far
//!   spending went over, compared with the cost of requests not yet charged at that moment.
//! - `verify`: after a run, check that every answered request has its audit records and a charge,
//!   and that the running totals equal the charges.
//! - `duplicates`: send cost reports again and check that nothing is charged twice.
//! - `totals`: record the ledger total and agentgateway's cost counter before a measured run.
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
const ISSUER: &str = "http://ledger-bench";
const AUDIENCE: &str = "ledger-bench-gateway";

/// The model the gateway configurations price at $1 per million input tokens and $2 per million
/// output tokens, so each request costs 500 x $1/M + 250 x $2/M = $0.001.
const MODEL: &str = "bench-model";
const INPUT_TOKENS: u64 = 500;
const OUTPUT_TOKENS: u64 = 250;
const COST_PER_REQUEST_NANOS: i64 = 1_000_000;

/// The start of every API key secret of the companion service, which looks up only values that
/// have it.
const KEY_PREFIX: &str = "agwp_";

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
        "totals" => totals(&options).await,
        "duplicates" => duplicates(&options).await,
        "probe" => probe(&options).await,
        _ => Err(format!(
            "unknown command {command:?}; expected keys, model, setup, load, overspend, verify, totals, duplicates, or probe"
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

/// Writes an API key for each benchmark user into the companion service's database, replacing
/// any an earlier run wrote, each with an hourly and a weekly budget that is never reached, as
/// the users who sign in with tokens have. Returns the keys' secrets, which are random and are
/// stored only as digests.
async fn create_keys(options: &Options, population: &Population) -> Result<Vec<String>> {
    let mut client = database(options).await?;
    let mut secrets = Vec::with_capacity(population.users);
    let (mut ids, mut teams, mut orgs) = (Vec::new(), Vec::new(), Vec::new());
    for user in 0..population.users {
        let mut random = [0_u8; 32];
        getrandom::fill(&mut random).map_err(|error| error.to_string())?;
        let random: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        secrets.push(format!("{KEY_PREFIX}{random}"));
        let (name, team, org) = population.member(user);
        ids.push(format!("key:{name}"));
        teams.push(team);
        orgs.push(org);
    }
    let transaction = client.transaction().await?;
    transaction
        .execute(
            "INSERT INTO organizations (id) SELECT DISTINCT unnest($1::text[])
             ON CONFLICT (id) DO NOTHING",
            &[&orgs],
        )
        .await?;
    transaction
        .execute(
            "INSERT INTO teams (id) SELECT DISTINCT unnest($1::text[])
             ON CONFLICT (id) DO NOTHING",
            &[&teams],
        )
        .await?;
    transaction
        .execute(
            "INSERT INTO users (id, kind, team_id, org_id, model_access, tool_access)
             SELECT id, 'key', team, org, true, false
             FROM unnest($1::text[], $2::text[], $3::text[]) AS k(id, team, org)
             ON CONFLICT (id) DO NOTHING",
            &[&ids, &teams, &orgs],
        )
        .await?;
    transaction
        .execute("DELETE FROM key_secrets WHERE key_id = ANY($1)", &[&ids])
        .await?;
    transaction
        .execute(
            "INSERT INTO key_secrets (hash, key_id, hint)
             SELECT sha256(convert_to(secret, 'UTF8')), id, right(secret, 4)
             FROM unnest($1::text[], $2::text[]) AS k(id, secret)",
            &[&ids, &secrets],
        )
        .await?;
    transaction
        .execute(
            "INSERT INTO budgets (owner_kind, owner_id, period_kind, limit_nanos)
             SELECT 'user', o.id, p.period, $2 FROM unnest($1::text[]) AS o(id)
             CROSS JOIN (VALUES ('hour'), ('week')) AS p(period)
             WHERE NOT EXISTS (
                 SELECT 1 FROM budgets b WHERE b.owner_kind = 'user' AND b.owner_id = o.id)",
            &[&ids, &UNREACHABLE_LIMIT_NANOS],
        )
        .await?;
    transaction.commit().await?;
    client
        .batch_execute("ANALYZE users; ANALYZE key_secrets; ANALYZE budgets")
        .await?;
    Ok(secrets)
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

async fn send(client: &reqwest::Client, url: &str, sign_in: &(&str, String)) -> Outcome {
    let started = Instant::now();
    let reply = client
        .post(url)
        .header(sign_in.0, &sign_in.1)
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

    // What each user signs in with: the header and its value.
    let sign_ins: Vec<(&str, String)> = match options.text("credential", "token").as_str() {
        "token" => {
            let signer = Signer::load(&options.keys_dir())?;
            (0..population.users)
                .map(|user| {
                    let (name, team, org) = population.member(user);
                    let token = signer.token(&name, &team, &org)?;
                    Ok(("authorization", format!("Bearer {token}")))
                })
                .collect::<Result<_>>()?
        }
        "api-key" => create_keys(options, &population)
            .await?
            .into_iter()
            .map(|secret| ("x-api-key", secret))
            .collect(),
        other => {
            return Err(format!("--credential must be token or api-key, not {other:?}").into());
        }
    };
    let sign_ins = Arc::new(sign_ins);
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
        let sign_ins = sign_ins.clone();
        let urls = urls.clone();
        workers.push(tokio::spawn(async move {
            let mut random = Random::new()?;
            let mut outcomes = Vec::new();
            let url = &urls[worker % urls.len()];
            while Instant::now() < end {
                let sign_in = &sign_ins[random.below(sign_ins.len())];
                let outcome = send(&client, url, sign_in).await;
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
        let token = signer.token(&subject, "overspend-team", "overspend-org")?;
        let sign_in = Arc::new(("authorization", format!("Bearer {token}")));
        let started = Instant::now();
        let mut workers = Vec::new();
        for worker in 0..concurrency {
            let client = client.clone();
            let sign_in = sign_in.clone();
            let url = urls[worker % urls.len()].clone();
            workers.push(tokio::spawn(async move {
                let mut outcomes = Vec::new();
                // Each worker stops at its first budget refusal: charges only grow, so every
                // later request would be refused too.
                while started.elapsed() < Duration::from_secs(120) {
                    let outcome = send(&client, &url, &sign_in).await;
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
                "SELECT c.request_id, c.cost_nanos, c.batch_id, b.xid::text,
                        (extract(epoch FROM b.commit_after) * 1e6)::bigint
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
                xid: row.get(3),
                commit_after: row.get(4),
            })
            .collect();
        // Whether each decision's budget read saw the crossing batch, decided by Postgres from
        // the read's snapshot and the batch's transaction id.
        let crossing_xid = find_crossing(limit_nanos, &charges).map(|crossing| crossing.xid);
        let decision_rows = database
            .query(
                "SELECT request_id, allowed, stage = 'backend',
                        CASE WHEN $2::text IS NOT NULL
                             THEN pg_visible_in_snapshot($2::text::xid8, budgets_snapshot) END
                 FROM audit_log WHERE user_id = $1",
                &[&user, &crossing_xid],
            )
            .await?;
        let decisions: Vec<Decision> = decision_rows
            .iter()
            .map(|row| Decision {
                request_id: row.get(0),
                allowed: row.get(1),
                backend: row.get(2),
                saw_crossing: row.get(3),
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

/// One charge of the user under test, with its batch.
struct ChargeRow {
    request_id: String,
    cost_nanos: i64,
    batch_id: i64,
    /// The batch's transaction id, as text.
    xid: String,
    /// The batch's last statement before its commit (microseconds since the epoch on Postgres's
    /// clock). Batches charging the same user update the same running-total row, so they commit
    /// one after another in this order.
    commit_after: i64,
}

/// One check decision (either stage) for the user under test.
struct Decision {
    request_id: String,
    allowed: bool,
    /// A backend check, which admits a request to the model; route checks only refuse early.
    backend: bool,
    /// Whether the check's budget read saw the crossing batch (from its snapshot); `None` if the
    /// check stored no snapshot or there is no crossing batch.
    saw_crossing: Option<bool>,
}

/// The first charge batch, in commit order, after which the user's charges reach the limit.
struct Crossing {
    xid: String,
    commit_after: i64,
    spent_before_nanos: i64,
    earlier_batches: HashSet<i64>,
}

fn find_crossing(limit_nanos: i64, charges: &[ChargeRow]) -> Option<Crossing> {
    let mut batches: Vec<(i64, &str, i64, i64)> = Vec::new();
    for charge in charges {
        match batches.iter_mut().find(|batch| batch.0 == charge.batch_id) {
            Some(batch) => batch.3 += charge.cost_nanos,
            None => batches.push((
                charge.batch_id,
                &charge.xid,
                charge.commit_after,
                charge.cost_nanos,
            )),
        }
    }
    batches.sort_by_key(|batch| batch.2);
    let mut spent_before_nanos = 0;
    let mut earlier_batches = HashSet::new();
    for (id, xid, commit_after, cost) in batches {
        if spent_before_nanos + cost >= limit_nanos {
            return Some(Crossing {
                xid: xid.to_owned(),
                commit_after,
                spent_before_nanos,
                earlier_batches,
            });
        }
        spent_before_nanos += cost;
        earlier_batches.insert(id);
    }
    None
}

/// The overspend of one run compared with the design's bound.
///
/// - Overspend is the final spending of the user's hourly budget, read from its running totals,
///   minus its limit. Whether the limit was reached is judged from the same running totals; the
///   charges, a separate source, locate the crossing batch.
/// - Whether a check saw the crossing batch is exact: Postgres tests the batch's transaction id
///   against the snapshot the check's budget read used.
/// - Every backend allow (every attempt of every request) that saw the crossing batch is a
///   violation: the check knew the limit was reached and allowed anyway.
/// - The bound is the eventual cost of the requests whose backend allows all did not see the
///   crossing batch and that no earlier batch charged: requests still running or whose report had
///   not arrived when the limit was reached.
/// - The run fails if the running total differs at all from the sum of the user's charge rows
///   (a lost or doubled addition), on any violation, any charge without a backend allow, overspend above the
///   bound, and whenever it cannot be judged: the limit was never reached, the charges never
///   cross it, no check refused the user after seeing the crossing batch, a backend allow has no
///   snapshot, or an answered request has no charge (or no request id) when settling ends.
#[derive(Debug, Default, PartialEq)]
struct Analysis {
    limit_nanos: i64,
    spent_nanos: i64,
    reached_limit: bool,
    /// The sum of the user's charge rows, which the running total must equal exactly.
    charged_nanos: i64,
    crossing_found: bool,
    spent_before_crossing_nanos: i64,
    bound_nanos: i64,
    bound_requests: u64,
    bound_requests_finished_before_commit: u64,
    backend_allows: u64,
    backend_allows_that_saw_crossing: u64,
    backend_allows_without_snapshot: u64,
    route_allows_that_saw_crossing: u64,
    refusals_that_saw_crossing: u64,
    charged_without_allow: u64,
    allowed_never_charged: u64,
    answered_without_charge: u64,
    answered_without_request_id: u64,
    report_delay_ms: Vec<f64>,
}

impl Analysis {
    fn overspend_nanos(&self) -> i64 {
        self.spent_nanos - self.limit_nanos
    }

    fn holds(&self) -> bool {
        self.spent_nanos == self.charged_nanos
            && self.reached_limit
            && self.overspend_nanos() >= 0
            && self.crossing_found
            && self.refusals_that_saw_crossing > 0
            && self.backend_allows_without_snapshot == 0
            && self.backend_allows_that_saw_crossing == 0
            && self.charged_without_allow == 0
            && self.answered_without_charge == 0
            && self.answered_without_request_id == 0
            && self.overspend_nanos() <= self.bound_nanos
    }

    fn to_json(&self) -> Value {
        json!({
            "limit": format_dollars(self.limit_nanos),
            "spent": format_dollars(self.spent_nanos),
            "charged": format_dollars(self.charged_nanos),
            "running_total_equals_charges": self.spent_nanos == self.charged_nanos,
            "reached_limit": self.reached_limit,
            "crossing_found_in_charges": self.crossing_found,
            "overspend": format_dollars(self.overspend_nanos()),
            "overspend_requests": self.overspend_nanos() as f64 / COST_PER_REQUEST_NANOS as f64,
            "bound": format_dollars(self.bound_nanos),
            "bound_requests": self.bound_requests,
            "bound_requests_finished_before_commit": self.bound_requests_finished_before_commit,
            "spent_before_crossing": format_dollars(self.spent_before_crossing_nanos),
            "bound_holds": self.holds(),
            "backend_allows": self.backend_allows,
            "backend_allows_that_saw_crossing": self.backend_allows_that_saw_crossing,
            "backend_allows_without_snapshot": self.backend_allows_without_snapshot,
            "route_allows_that_saw_crossing": self.route_allows_that_saw_crossing,
            "refusals_that_saw_crossing": self.refusals_that_saw_crossing,
            "charged_without_allow": self.charged_without_allow,
            "allowed_never_charged": self.allowed_never_charged,
            "answered_without_charge": self.answered_without_charge,
            "answered_without_request_id": self.answered_without_request_id,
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
        charged_nanos: charges.iter().map(|charge| charge.cost_nanos).sum(),
        ..Analysis::default()
    };
    let charged: HashMap<&str, &ChargeRow> = charges
        .iter()
        .map(|charge| (charge.request_id.as_str(), charge))
        .collect();
    for charge in charges {
        if let Some(done) = finished.get(&charge.request_id) {
            analysis
                .report_delay_ms
                .push((charge.commit_after - done) as f64 / 1e3);
        }
    }
    analysis.report_delay_ms.sort_by(f64::total_cmp);
    analysis.answered_without_charge = finished
        .keys()
        .filter(|id| !charged.contains_key(id.as_str()))
        .count() as u64;

    // Every backend allow of each request: whether any saw the crossing batch, and whether any
    // has no snapshot.
    let mut admitted: HashMap<&str, (bool, bool)> = HashMap::new();
    for decision in decisions {
        match (decision.allowed, decision.backend) {
            (true, true) => {
                analysis.backend_allows += 1;
                let entry = admitted.entry(&decision.request_id).or_default();
                match decision.saw_crossing {
                    Some(true) => {
                        analysis.backend_allows_that_saw_crossing += 1;
                        entry.0 = true;
                    }
                    Some(false) => {}
                    None => {
                        analysis.backend_allows_without_snapshot += 1;
                        entry.1 = true;
                    }
                }
            }
            (true, false) => {
                if decision.saw_crossing == Some(true) {
                    analysis.route_allows_that_saw_crossing += 1;
                }
            }
            (false, _) => {
                if decision.saw_crossing == Some(true) {
                    analysis.refusals_that_saw_crossing += 1;
                }
            }
        }
    }
    analysis.charged_without_allow = charges
        .iter()
        .filter(|charge| !admitted.contains_key(charge.request_id.as_str()))
        .count() as u64;
    analysis.allowed_never_charged = admitted
        .keys()
        .filter(|id| !charged.contains_key(*id))
        .count() as u64;

    let Some(crossing) = find_crossing(limit_nanos, charges) else {
        return analysis;
    };
    analysis.crossing_found = true;
    analysis.spent_before_crossing_nanos = crossing.spent_before_nanos;
    for (id, (saw, unknown)) in &admitted {
        if *saw || *unknown {
            continue;
        }
        if let Some(charge) = charged.get(id)
            && !crossing.earlier_batches.contains(&charge.batch_id)
        {
            analysis.bound_nanos += charge.cost_nanos;
            analysis.bound_requests += 1;
            if finished
                .get(*id)
                .is_some_and(|done| *done < crossing.commit_after)
            {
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
    let metric_total_nanos = gateway_cost_metric_nanos(options).await?;
    let stats = ledger_stats(options).await?;
    // Reconcile only the measured run: subtract the totals recorded just before it.
    let (ledger_before, metric_before) = match options.0.get("before") {
        Some(path) => {
            let before: Value = serde_json::from_slice(&std::fs::read(path)?)?;
            let read = |name: &str| {
                before[name]
                    .as_i64()
                    .ok_or_else(|| format!("{path} has no {name}"))
            };
            (read("ledger_total_nanos")?, read("metric_total_nanos")?)
        }
        None => (0, 0),
    };
    let restart = match (
        options.0.get("load"),
        options.0.get("restart-requested-at"),
        options.0.get("restarted-at"),
    ) {
        (Some(load), Some(requested_at), Some(restarted_at)) => {
            if !options.0.contains_key("before") {
                return Err(
                    "a restart verdict needs --before, to reconcile the measured run".into(),
                );
            }
            let load: Value = serde_json::from_slice(&std::fs::read(load)?)?;
            Some(restart_traffic(
                &load,
                requested_at.parse()?,
                restarted_at.parse()?,
            )?)
        }
        (None, None, None) => None,
        _ => {
            return Err("--load, --restart-requested-at, and --restarted-at go together".into());
        }
    };
    let check = RestartCheck {
        restart,
        reports: Reports::parse(&options.text("reports", "via-collector"))?,
        answered_without_request_id: answered_without_request_id as u64,
        without_route_record: without_route_record as u64,
        without_backend_record: without_backend_record as u64,
        without_charge: without_charge as u64,
        mismatched_totals: mismatched as u64,
        ledger_total_nanos: ledger_total - ledger_before,
        metric_total_nanos: metric_total_nanos - metric_before,
    };
    let failures = check.failures();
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
        "gateway_cost_metric_total": format_dollars(metric_total_nanos),
        "measured_run_ledger_total": format_dollars(ledger_total - ledger_before),
        "measured_run_cost_metric_total": format_dollars(metric_total_nanos - metric_before),
        "restart_traffic": restart.map(|traffic| json!({
            "successes_before_restart": traffic.ok_before,
            "refusals_during_restart": traffic.refusals_during,
            "successes_after_restart": traffic.ok_after,
        })),
        "ledger_stats": stats,
        "reports": options.text("reports", "via-collector"),
        "failures": failures,
        "passed": failures.is_empty(),
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    write_result(options, &label, &report)?;
    if !failures.is_empty() {
        return Err(format!("verification failed: {}", failures.join("; ")).into());
    }
    Ok(())
}

/// How cost reports reached the ledger in a run, which decides whether lost reports are allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reports {
    /// Through the collector's disk-backed queue: no report may be lost.
    ViaCollector,
    /// Straight from agentgateway, which does not resend a failed export: reports may be lost,
    /// but comparing the ledger with agentgateway's cost counter must find exactly the gap.
    Direct,
}

impl Reports {
    fn parse(text: &str) -> Result<Self> {
        match text {
            "via-collector" => Ok(Self::ViaCollector),
            "direct" => Ok(Self::Direct),
            _ => Err(format!("--reports must be via-collector or direct, not {text:?}").into()),
        }
    }
}

/// The verdict of a verification after a run.
struct RestartCheck {
    /// The measured run's traffic around the restart, when a restart was made.
    restart: Option<RestartTraffic>,
    reports: Reports,
    answered_without_request_id: u64,
    without_route_record: u64,
    without_backend_record: u64,
    without_charge: u64,
    mismatched_totals: u64,
    ledger_total_nanos: i64,
    metric_total_nanos: i64,
}

/// agentgateway's cost counter is a floating-point sum; differences below a millionth of a
/// dollar are rounding.
const METRIC_TOLERANCE_NANOS: i64 = 1_000;

impl RestartCheck {
    /// Why the run fails; empty if it passes.
    fn failures(&self) -> Vec<String> {
        let mut failures = Vec::new();
        if let Some(traffic) = self.restart {
            // The run must actually have overlapped the outage: traffic succeeding before it,
            // refused during it, and succeeding again after it.
            if traffic.ok_before == 0 {
                failures.push("no request succeeded before the restart".to_owned());
            }
            if traffic.refusals_during == 0 {
                failures.push("no request was refused during the restart".to_owned());
            }
            if traffic.ok_after == 0 {
                failures.push("no request succeeded after the restart".to_owned());
            }
        }
        for (count, what) in [
            (
                self.answered_without_request_id,
                "answered requests without a request id",
            ),
            (
                self.without_route_record,
                "answered requests without a route audit record",
            ),
            (
                self.without_backend_record,
                "answered requests without a backend audit record",
            ),
            (
                self.mismatched_totals,
                "running totals that differ from their charges",
            ),
        ] {
            if count > 0 {
                failures.push(format!("{count} {what}"));
            }
        }
        let gap = self.metric_total_nanos - self.ledger_total_nanos;
        let lost = i64::try_from(self.without_charge).unwrap_or(i64::MAX) * COST_PER_REQUEST_NANOS;
        match self.reports {
            Reports::ViaCollector if self.without_charge > 0 => failures.push(format!(
                "{} answered requests were never charged",
                self.without_charge
            )),
            _ => {}
        }
        if (gap - lost).abs() > METRIC_TOLERANCE_NANOS {
            failures.push(format!(
                "the cost counter exceeds the ledger by {}, but the uncharged requests cost {}",
                format_dollars(gap),
                format_dollars(lost)
            ));
        }
        failures
    }
}

/// A measured run's traffic around a Postgres restart, from its load result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RestartTraffic {
    /// Successful answers in time buckets that ended before the restart was requested.
    ok_before: u64,
    /// Refusals (503 from the service, 403 from the gateway's timeout) in time buckets between
    /// the restart request and a second after the restart command returned.
    refusals_during: u64,
    /// Successful answers in time buckets starting a whole second or more after the restart
    /// command returned.
    ok_after: u64,
}

/// Counts a load result's answers around a restart requested during second `requested_at` and
/// finished during second `restarted_at` (seconds since the epoch, rounded down).
fn restart_traffic(load: &Value, requested_at: i64, restarted_at: i64) -> Result<RestartTraffic> {
    let started = load["started_at_unix_ms"]
        .as_i64()
        .ok_or("the load result has no start time")?;
    let bucket = load["timeline_bucket_ms"]
        .as_i64()
        .ok_or("the load result has no bucket size")?;
    let timeline = load["timeline"]
        .as_array()
        .ok_or("the load result has no timeline")?;
    let requested = requested_at * 1_000;
    let recovered = (restarted_at + 1) * 1_000;
    let mut traffic = RestartTraffic {
        ok_before: 0,
        refusals_during: 0,
        ok_after: 0,
    };
    for (index, counts) in timeline.iter().enumerate() {
        let start = started + index as i64 * bucket;
        let count = |status: &str| counts[status].as_u64().unwrap_or(0);
        if start + bucket <= requested {
            traffic.ok_before += count("200");
        }
        if start + bucket > requested && start < recovered {
            traffic.refusals_during += count("503") + count("403");
        }
        if start >= recovered {
            traffic.ok_after += count("200");
        }
    }
    Ok(traffic)
}

/// Waits until no new charges arrive for five seconds, then records the ledger total and
/// agentgateway's cost counter, so a later verification can reconcile only what came after.
async fn totals(options: &Options) -> Result<()> {
    let label = options.text("label", "totals");
    let database = database(options).await?;
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut last = -1_i64;
    let mut unchanged_since = Instant::now();
    loop {
        let count: i64 = database
            .query_one("SELECT count(*) FROM charges", &[])
            .await?
            .get(0);
        if count != last {
            last = count;
            unchanged_since = Instant::now();
        }
        if unchanged_since.elapsed() > Duration::from_secs(5) {
            break;
        }
        if Instant::now() > deadline {
            return Err("charges kept arriving for a minute; cannot take a stable total".into());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let ledger_total_nanos: i64 = database
        .query_one(
            "SELECT coalesce(sum(cost_nanos), 0)::bigint FROM charges",
            &[],
        )
        .await?
        .get(0);
    let metric_total_nanos = gateway_cost_metric_nanos(options).await?;
    let report = json!({
        "label": label,
        "ledger_total_nanos": ledger_total_nanos,
        "metric_total_nanos": metric_total_nanos,
    });
    println!("{}", serde_json::to_string(&report)?);
    write_result(options, &label, &report)
}

/// The sum of agentgateway's cost counter over both gateways, in nano-dollars.
async fn gateway_cost_metric_nanos(options: &Options) -> Result<i64> {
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
    Ok((total * NANOS_PER_DOLLAR as f64).round() as i64)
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
    let before = charge_totals(&database).await?;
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
    let after = charge_totals(&database).await?;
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
async fn charge_totals(database: &tokio_postgres::Client) -> Result<(i64, i64)> {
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

    const COST: i64 = COST_PER_REQUEST_NANOS;

    fn charge(id: &str, batch_id: i64) -> ChargeRow {
        ChargeRow {
            request_id: id.to_owned(),
            cost_nanos: COST,
            batch_id,
            xid: format!("{}", 1000 + batch_id),
            commit_after: batch_id * 100,
        }
    }

    fn decision(id: &str, allowed: bool, backend: bool, saw: Option<bool>) -> Decision {
        Decision {
            request_id: id.to_owned(),
            allowed,
            backend,
            saw_crossing: saw,
        }
    }

    fn allow(id: &str, saw: bool) -> Decision {
        decision(id, true, true, Some(saw))
    }

    fn refusal() -> Decision {
        decision("z", false, false, Some(true))
    }

    /// Limit of two requests. Batch 1 charges a; batch 2 charges b and c and crosses the limit;
    /// batch 3 charges d.
    fn charges() -> Vec<ChargeRow> {
        vec![
            charge("a", 1),
            charge("b", 2),
            charge("c", 2),
            charge("d", 3),
        ]
    }

    /// No check that allowed saw the crossing batch, and one refusal did.
    fn holding_decisions() -> Vec<Decision> {
        vec![
            allow("a", false),
            allow("b", false),
            allow("c", false),
            allow("d", false),
            refusal(),
        ]
    }

    fn run(limit: i64, spent: i64, charges: &[ChargeRow], decisions: &[Decision]) -> Analysis {
        analyse(limit, spent, charges, decisions, &HashMap::new())
    }

    #[test]
    fn requests_allowed_without_seeing_the_crossing_make_up_the_bound() {
        let analysis = run(2 * COST, 4 * COST, &charges(), &holding_decisions());
        assert!(analysis.reached_limit);
        assert!(analysis.crossing_found);
        assert_eq!(analysis.spent_before_crossing_nanos, COST);
        assert_eq!(analysis.bound_nanos, 3 * COST);
        assert_eq!(analysis.overspend_nanos(), 2 * COST);
        assert!(analysis.holds());
    }

    /// $0.049 already committed, one $0.001 charge crosses the $0.05 limit, and two later
    /// requests were allowed by checks that saw that crossing charge.
    #[test]
    fn allows_that_saw_the_crossing_charge_fail_the_run() {
        let mut charges: Vec<ChargeRow> = (0..49).map(|n| charge(&format!("r{n}"), 1)).collect();
        charges.push(charge("x", 2));
        charges.push(charge("y", 3));
        charges.push(charge("w", 3));
        let mut decisions: Vec<Decision> = charges
            .iter()
            .filter(|charge| charge.batch_id < 3)
            .map(|charge| allow(&charge.request_id, false))
            .collect();
        decisions.push(allow("y", true));
        decisions.push(allow("w", true));
        decisions.push(refusal());
        let analysis = run(50 * COST, 51 * COST, &charges, &decisions);
        assert_eq!(analysis.spent_before_crossing_nanos, 49 * COST);
        assert_eq!(analysis.backend_allows_that_saw_crossing, 2);
        // Only x, decided before the crossing, counts toward the bound.
        assert_eq!(analysis.bound_nanos, COST);
        assert!(!analysis.holds());
    }

    #[test]
    fn any_attempt_that_saw_the_crossing_is_a_violation() {
        let mut decisions = holding_decisions();
        // A retry of d whose check saw the crossing batch.
        decisions.push(allow("d", true));
        let analysis = run(2 * COST, 4 * COST, &charges(), &decisions);
        assert_eq!(analysis.backend_allows_that_saw_crossing, 1);
        assert_eq!(analysis.bound_nanos, 2 * COST);
        assert!(!analysis.holds());
    }

    #[test]
    fn route_allows_that_saw_the_crossing_are_reported_but_do_not_admit() {
        let mut decisions = holding_decisions();
        decisions.push(decision("d", true, false, Some(true)));
        let analysis = run(2 * COST, 4 * COST, &charges(), &decisions);
        assert_eq!(analysis.route_allows_that_saw_crossing, 1);
        assert!(analysis.holds());
    }

    #[test]
    fn a_backend_allow_without_a_snapshot_fails_the_run() {
        let mut decisions = holding_decisions();
        decisions[3] = decision("d", true, true, None);
        let analysis = run(2 * COST, 4 * COST, &charges(), &decisions);
        assert_eq!(analysis.backend_allows_without_snapshot, 1);
        assert!(!analysis.holds());
    }

    #[test]
    fn a_running_total_below_its_charges_fails() {
        // $0.10 of charges, but the running total says $0.075, against a $0.05 limit.
        let quarter = |id: &str, batch_id: i64| ChargeRow {
            cost_nanos: 25_000_000,
            ..charge(id, batch_id)
        };
        let charges = [
            quarter("a", 1),
            quarter("b", 2),
            quarter("c", 2),
            quarter("d", 3),
        ];
        let analysis = run(50_000_000, 75_000_000, &charges, &holding_decisions());
        assert_eq!(analysis.charged_nanos, 100_000_000);
        assert!(analysis.reached_limit);
        assert!(!analysis.holds());
    }

    #[test]
    fn spending_beyond_the_charges_fails_the_bound() {
        // The running total says more was spent than these requests cost (a double charge).
        let analysis = run(2 * COST, 6 * COST, &charges(), &holding_decisions());
        assert!(!analysis.holds());
    }

    #[test]
    fn a_run_that_never_reaches_the_limit_fails() {
        let analysis = run(10 * COST, 4 * COST, &charges(), &holding_decisions());
        assert!(!analysis.reached_limit);
        assert!(!analysis.crossing_found);
        assert!(!analysis.holds());
    }

    #[test]
    fn a_run_whose_running_total_stays_below_the_limit_fails_even_if_charges_cross() {
        let analysis = run(2 * COST, COST, &charges(), &holding_decisions());
        assert!(analysis.crossing_found);
        assert!(!analysis.reached_limit);
        assert!(!analysis.holds());
    }

    #[test]
    fn a_run_with_no_refusal_that_saw_the_crossing_fails() {
        let mut decisions = holding_decisions();
        decisions.pop();
        let analysis = run(2 * COST, 4 * COST, &charges(), &decisions);
        assert_eq!(analysis.refusals_that_saw_crossing, 0);
        assert!(!analysis.holds());
    }

    #[test]
    fn an_answered_request_without_a_charge_fails() {
        let finished = HashMap::from([("a".to_owned(), 5), ("e".to_owned(), 6)]);
        let analysis = analyse(
            2 * COST,
            4 * COST,
            &charges(),
            &holding_decisions(),
            &finished,
        );
        assert_eq!(analysis.answered_without_charge, 1);
        assert!(!analysis.holds());
    }

    #[test]
    fn an_answer_without_a_request_id_fails() {
        let mut analysis = run(2 * COST, 4 * COST, &charges(), &holding_decisions());
        assert!(analysis.holds());
        analysis.answered_without_request_id = 1;
        assert!(!analysis.holds());
    }

    fn clean(reports: Reports) -> RestartCheck {
        RestartCheck {
            restart: Some(RestartTraffic {
                ok_before: 100,
                refusals_during: 10,
                ok_after: 100,
            }),
            reports,
            answered_without_request_id: 0,
            without_route_record: 0,
            without_backend_record: 0,
            without_charge: 0,
            mismatched_totals: 0,
            ledger_total_nanos: 100 * COST,
            metric_total_nanos: 100 * COST + 3,
        }
    }

    #[test]
    fn a_clean_restart_passes_either_way() {
        assert!(clean(Reports::ViaCollector).failures().is_empty());
        assert!(clean(Reports::Direct).failures().is_empty());
    }

    #[test]
    fn missing_audit_records_or_ids_or_wrong_totals_fail_a_restart() {
        for change in [
            |check: &mut RestartCheck| check.without_route_record = 1,
            |check: &mut RestartCheck| check.without_backend_record = 1,
            |check: &mut RestartCheck| check.answered_without_request_id = 1,
            |check: &mut RestartCheck| check.mismatched_totals = 1,
        ] {
            let mut check = clean(Reports::Direct);
            change(&mut check);
            assert_eq!(check.failures().len(), 1);
        }
    }

    #[test]
    fn lost_reports_fail_through_the_collector_but_not_directly_if_reconciliation_finds_them() {
        let mut lost = clean(Reports::ViaCollector);
        lost.without_charge = 3;
        lost.metric_total_nanos += 3 * COST;
        assert_eq!(lost.failures().len(), 1);
        lost.reports = Reports::Direct;
        assert!(lost.failures().is_empty());
    }

    #[test]
    fn a_restart_the_traffic_did_not_overlap_fails() {
        for change in [
            |traffic: &mut RestartTraffic| traffic.ok_before = 0,
            |traffic: &mut RestartTraffic| traffic.refusals_during = 0,
            |traffic: &mut RestartTraffic| traffic.ok_after = 0,
        ] {
            let mut check = clean(Reports::ViaCollector);
            if let Some(traffic) = check.restart.as_mut() {
                change(traffic);
            }
            assert_eq!(check.failures().len(), 1);
        }
        let mut check = clean(Reports::ViaCollector);
        check.restart = None;
        assert!(check.failures().is_empty(), "no restart was made");
    }

    #[test]
    fn traffic_is_counted_before_during_and_after_the_restart() {
        let load = json!({
            "started_at_unix_ms": 1_000_000,
            "timeline_bucket_ms": 500,
            "timeline": [
                {"200": 5}, {"200": 4, "503": 1}, {"503": 2, "403": 1}, {"200": 7}, {"200": 1},
            ],
        });
        // Requested during second 1,000 (from 1,000,000 ms); finished during second 1,000, so
        // recovery counts from 1,001,000 ms.
        assert_eq!(
            restart_traffic(&load, 1_000, 1_000).expect("valid"),
            RestartTraffic {
                ok_before: 0,
                refusals_during: 1,
                ok_after: 8,
            }
        );
        // Requested during second 1,001; finished during second 1,001.
        assert_eq!(
            restart_traffic(&load, 1_001, 1_001).expect("valid"),
            RestartTraffic {
                ok_before: 9,
                refusals_during: 3,
                ok_after: 1,
            }
        );
    }

    #[test]
    fn a_gap_reconciliation_does_not_explain_fails() {
        let mut check = clean(Reports::Direct);
        check.without_charge = 3;
        check.metric_total_nanos += 2 * COST;
        assert_eq!(check.failures().len(), 1);
        let mut check = clean(Reports::Direct);
        check.metric_total_nanos += COST;
        assert_eq!(check.failures().len(), 1);
    }

    #[test]
    fn a_charge_without_an_allow_fails() {
        let mut decisions = holding_decisions();
        decisions.retain(|decision| decision.request_id != "d");
        let analysis = run(2 * COST, 4 * COST, &charges(), &decisions);
        assert_eq!(analysis.charged_without_allow, 1);
        assert!(!analysis.holds());
    }
}
