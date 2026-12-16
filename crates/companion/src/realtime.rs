//! A bounded WebSocket relay for one trusted, flat token rate backend.
use crate::{
    Error,
    config::Config,
    ledger::{self, PriceSource, Report},
    metrics::Metrics,
    period::Zone,
    prices::Prices,
};
use axum::{
    Router,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode},
    response::Response,
    routing::get,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::sync::watch;
use tokio_tungstenite::{connect_async, tungstenite::Message as Upstream};

#[derive(Clone, Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub endpoint: String,
    pub model: String,
    pub provider: String,
    pub max_seconds: std::num::NonZeroU32,
}

impl Settings {
    pub fn checked(
        &self,
        config: &Config,
        prices: &Prices,
    ) -> Result<(reqwest::Url, (u64, u64)), Error> {
        let mut url = reqwest::Url::parse(&self.endpoint)?;
        if url.scheme() != "ws"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || !config.model_routes()?.contains_key(&self.model)
        {
            return Err("Realtime requires a routed model and a private ws endpoint without credentials, query, or fragment.".into());
        }
        url.query_pairs_mut().append_pair("model", &self.model);
        let rates = prices
            .realtime_rates(&self.model, &self.provider)
            .ok_or("realtime requires flat input and output token rates")?;
        Ok((url, rates))
    }
}

#[derive(Clone)]
struct Relay {
    claims: deadpool_postgres::Pool,
    audit: Arc<std::sync::OnceLock<crate::audit::AuditLog>>,
    charge_pool: deadpool_postgres::Pool,
    pool: deadpool_postgres::Pool,
    zone: Zone,
    metrics: Arc<Metrics>,
    stop: watch::Receiver<bool>,
    _active: tokio::sync::mpsc::Sender<()>,
    endpoint: String,
    rates: (u64, u64),
    version: String,
    model: String,
    duration: Duration,
}

pub(crate) fn router(
    config: &Config,
    prices: &Prices,
    services: (
        Arc<std::sync::OnceLock<crate::audit::AuditLog>>,
        deadpool_postgres::Pool,
    ),
    zone: Zone,
    metrics: Arc<Metrics>,
    stop: watch::Receiver<bool>,
    active: tokio::sync::mpsc::Sender<()>,
) -> Result<Router, Error> {
    let Some(settings) = &config.realtime else {
        return Ok(Router::new());
    };
    let (url, rates) = settings.checked(config, prices)?;
    let relay = Relay {
        _active: active,
        claims: crate::db::pool_with_settings(
            config.database_connection()?,
            2,
            &["statement_timeout=1000", "lock_timeout=250"],
        )?,
        pool: crate::db::pool_with_settings(
            config.database_connection()?,
            config.database.pool_size.min(4),
            &["statement_timeout=1000"],
        )?,
        audit: services.0,
        charge_pool: services.1,
        zone,
        metrics,
        stop,
        endpoint: url.to_string(),
        rates,
        model: settings.model.clone(),
        version: prices.version().ok_or("missing price version")?.into(),
        duration: Duration::from_secs(settings.max_seconds.get().into()),
    };
    Ok(Router::new()
        .route("/v1/realtime", get(upgrade))
        .with_state(relay))
}

const WRITE_LIMIT: Duration = Duration::from_secs(5);
const LIMIT: usize = 1024 * 1024;
async fn upgrade(
    State(relay): State<Relay>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    let id = headers
        .get(crate::REQUEST_ID_HEADER)
        .and_then(|h| h.to_str().ok())
        .filter(|id| crate::is_request_id(id))
        .ok_or(StatusCode::FORBIDDEN)?
        .to_owned();
    let session = tokio::time::timeout(Duration::from_secs(3), relay.claim(&id))
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::FORBIDDEN)?;
    if let Some(refusal) = session
        .checked_refusal(&relay)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    {
        return Ok(crate::http::refused(&refusal));
    }
    let (mut backend, _) =
        tokio::time::timeout(Duration::from_secs(5), connect_async(&relay.endpoint))
            .await
            .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
    let deadline = tokio::time::Instant::now() + relay.duration;
    Ok(ws
        .max_message_size(LIMIT)
        .max_frame_size(LIMIT)
        .on_upgrade(move |mut client| async move {
            let mut stop = relay.stop.clone();
            let mut delivered = std::collections::HashSet::new();
            tokio::select! {
                biased;
                _ = stop.wait_for(|value| *value) => {},
                _ = tokio::time::sleep_until(deadline) => {},
                result = session.run(&relay, &mut client, &mut backend,&mut delivered) => {
                    if result.is_err() {
                        tracing::warn!("closing realtime session after relay or accounting error");
                    }
                },
            }
            // Close upstream first. A completion may already be queued when the
            // client disconnects, a deadline expires or the service stops.
            let _ = tokio::time::timeout(Duration::from_millis(100), backend.close(None)).await;
            // Drop the socket even if the peer stops reading the close frame.
            let _ = tokio::time::timeout(
                Duration::from_millis(200),
                client.send(Message::Close(None)),
            )
            .await;
            drop(client);
            let drain = async {
                while let Some(Ok(frame)) = backend.next().await {
                    if let Upstream::Text(text) = frame
                        && let Ok(event) = serde_json::from_str::<Value>(&text)
                        && event["type"] == "response.done"
                        && let Some(report) = usage(&session.id, &event["response"], relay.rates)
                        && !delivered.contains(&report.request_id)
                    {
                        return Some(report);
                    }
                }
                None
            };
            if let Ok(Some(report)) = tokio::time::timeout(Duration::from_millis(500), drain).await
                && record(relay, report, session.owners.clone()).await.is_err()
            {
                tracing::error!("failed to record final realtime response");
            }
        }))
}

struct Session {
    approval: crate::check::pipeline::AuditRecord,
    id: String,
    owners: ledger::Owners,
    start: i64,
    budget_ids: std::collections::HashSet<i64>,
}
impl Relay {
    async fn claim(&self, id: &str) -> Result<Option<Session>, Error> {
        let client = self.claims.get().await?;
        let row=client.query_opt("WITH approved AS (
            SELECT a.request_id,a.user_id,a.team_id,a.org_id,a.recorded_at,s.budget_ids,s.caller_kind,s.roles,s.model_group,s.policy_version,s.policy_reason
            FROM audit_log a JOIN audit_log s ON s.request_id=a.request_id
            WHERE a.point='gateway' AND a.allowed AND a.action='realtime' AND a.request_id=$1
              AND a.model=$2 AND a.recorded_at > now()-interval '15 seconds'
              AND s.point='server' AND s.allowed AND s.action=a.action
              AND s.server_label='realtime' AND s.model=a.model AND s.price_version=$3
            ORDER BY s.id DESC LIMIT 1
        ), claimed AS (
            INSERT INTO realtime_sessions (request_id) SELECT request_id FROM approved
            ON CONFLICT DO NOTHING RETURNING request_id
        )
        SELECT a.user_id,a.team_id,a.org_id,floor(extract(epoch FROM a.recorded_at))::bigint,a.budget_ids,a.caller_kind,ARRAY(SELECT jsonb_array_elements_text(a.roles)),a.model_group,a.policy_version,a.policy_reason
        FROM approved a JOIN claimed USING (request_id)",&[&id,&self.model,&self.version]).await?;
        let Some(row) = row else { return Ok(None) };
        let mut approval =
            crate::check::pipeline::AuditRecord::new(SystemTime::now(), "server", "/v1/realtime");
        approval.request_id = Some(id.into());
        approval.server_label = Some("realtime".into());
        approval.model = Some(self.model.clone());
        approval.caller_kind = match row.try_get::<_, Option<&str>>(5)? {
            Some("token") => Some("token"),
            Some("api_key") => Some("api_key"),
            _ => return Err("missing caller kind".into()),
        };
        approval.roles = Some(row.try_get(6)?);
        approval.model_group = row.try_get(7)?;
        approval.policy_version = row.try_get(8)?;
        approval.policy_reason = row.try_get(9)?;
        approval.user = row.try_get(0)?;
        approval.team = row.try_get(1)?;
        approval.org = row.try_get(2)?;
        Ok(Some(Session {
            approval,
            id: id.into(),
            owners: ledger::Owners {
                user: row.try_get(0)?,
                team: row.try_get(1)?,
                org: row.try_get(2)?,
            },
            start: row.try_get(3)?,
            budget_ids: row.try_get::<_, Vec<i64>>(4)?.into_iter().collect(),
        }))
    }
}

impl Session {
    // An intervening charge or reset can invalidate the earlier approval. Append
    // that decision under the original request so request history shows the refusal.
    async fn audit_refusal(
        &self,
        r: &Relay,
        refusal: &crate::check::pipeline::Refusal,
        ids: Option<Vec<i64>>,
    ) -> Result<(), Error> {
        use crate::check::pipeline::AuditStage;
        let mut decision = self.approval.clone();
        decision.recorded_at = SystemTime::now();
        decision.budget_ids = ids;
        decision.status = i16::try_from(refusal.status)?;
        decision.reason = refusal.reason.clone();
        r.audit
            .get()
            .ok_or("audit writer unavailable")?
            .record(decision)
            .await
    }

    async fn refusal(
        &self,
        r: &Relay,
    ) -> Result<(Option<crate::check::pipeline::Refusal>, Vec<i64>), Error> {
        let now = ledger::epoch_seconds(SystemTime::now());
        let budgets = tokio::time::timeout(
            Duration::from_secs(3),
            ledger::budgets_for(&r.pool, &self.owners, now, &r.zone),
        )
        .await??;
        let ids = budgets.iter().map(|b| b.id).collect();
        if let Some(budget) = budgets
            .iter()
            .filter(|b| b.used_up())
            .max_by_key(|b| b.period_end)
        {
            return Ok((Some(ledger::used_up(budget, now, &r.zone)), ids));
        }
        let unchanged = budgets.len() == self.budget_ids.len()
            && budgets.iter().all(|b| {
                self.budget_ids.contains(&b.id)
                    && (b.period_start..b.period_end).contains(&self.start)
            });
        Ok((
            (!unchanged).then(|| {
                crate::check::pipeline::Refusal::new(
                    409,
                    "budget_changed",
                    "Budgets changed. Reconnect to start a new session.",
                    "budget period or membership changed",
                )
            }),
            ids,
        ))
    }

    async fn checked_refusal(
        &self,
        relay: &Relay,
    ) -> Result<Option<crate::check::pipeline::Refusal>, Error> {
        let started = std::time::Instant::now();
        use crate::metrics::{CheckOutcome, Point, Stage};
        let (decision, ids, outcome) = match self.refusal(relay).await {
            Ok((decision, ids)) => (decision, Some(ids), CheckOutcome::Refused),
            Err(_) => {
                relay.metrics.count_stage_error(Stage::Budget);
                (
                    Some(crate::check::pipeline::Refusal::failed(
                        "realtime budget check failed",
                    )),
                    None,
                    CheckOutcome::Failed,
                )
            }
        };
        if let Some(refusal) = decision {
            let audit = self.audit_refusal(relay, &refusal, ids).await;
            relay.metrics.count_check(
                Point::Server,
                if audit.is_ok() {
                    outcome
                } else {
                    CheckOutcome::Failed
                },
                started.elapsed().as_secs_f64(),
            );
            audit?;
            return Ok(Some(refusal));
        }
        Ok(None)
    }

    async fn run(
        &self,
        r: &Relay,
        client: &mut WebSocket,
        backend: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        delivered: &mut std::collections::HashSet<String>,
    ) -> Result<(), Error> {
        let tick = tokio::time::sleep(Duration::from_secs(1));
        tokio::pin!(tick);
        let mut pending: Option<(String, Value)> = None;
        // A repeated frame differs from a retry of the same database transaction.
        loop {
            tokio::select! {
                _ = &mut tick, if !self.budget_ids.is_empty() => {
                    if self.checked_refusal(r).await?.is_some() {break}
                    // Schedule from completion so a slow read cannot keep winning.
                    tick.as_mut().reset(tokio::time::Instant::now()+Duration::from_secs(1));
                },
                message = backend.next() => match message.transpose()? {
                    Some(Upstream::Text(text)) => {
                        let mut event: Value = serde_json::from_str(&text)?;
                        if event["type"]=="error"
                            && let Some((id,original))=&pending
                            && event["error"]["event_id"].as_str()==Some(id.as_str()) {
                            event["error"]["event_id"]=original.clone();
                            pending=None;
                        }
                        let done = event["type"] == "response.done";
                        if done {
                            let report = usage(&self.id, &event["response"], r.rates)
                                .ok_or("invalid realtime usage")?;
                            // Finish recording received usage even if the socket times out.
                            if !delivered.insert(report.request_id.clone()) {continue;}
                            tokio::spawn(record(r.clone(), report,self.owners.clone())).await??;
                            pending = None;
                        }
                        // A failed balance read must close the session without withholding paid output.
                        tokio::time::timeout(WRITE_LIMIT,client.send(Message::Text(event.to_string().into()))).await??;
                        if done && self.checked_refusal(r).await?.is_some() { break }
                    }
                    Some(Upstream::Ping(_) | Upstream::Pong(_)) => {},
                    _ => break,
                },
                message = client.recv() => match message.transpose()? {
                    Some(Message::Text(text)) => {
                        let mut event: Value = serde_json::from_str(&text)?;
                        match event["type"].as_str() {
                            Some("response.create") if pending.is_none() && self.checked_refusal(r).await?.is_none() => {
                                // Only an error tied to this create may release its slot.
                                let id=crate::check::pipeline::new_request_id()?;
                                let original=event["event_id"].clone();
                                if !original.is_null() && !original.is_string(){break}
                                event["event_id"]=Value::String(id.clone());
                                pending=Some((id,original));
                            },
                            Some("conversation.item.create" | "input_audio_buffer.append" |
                                "input_audio_buffer.commit" | "input_audio_buffer.clear" | "response.cancel") => {},
                            _ => break,
                        }
                        // Forward the parsed object so duplicate keys cannot change its meaning.
                        tokio::time::timeout(WRITE_LIMIT,backend.send(Upstream::Text(event.to_string().into()))).await??;
                    }
                    Some(Message::Ping(_) | Message::Pong(_)) => {},
                    _ => break,
                },
            }
        }
        Ok(())
    }
}

async fn record(relay: Relay, report: Report, owners: ledger::Owners) -> Result<(), Error> {
    // A retry uses the same response key, including after an uncertain commit.
    let attempt = async {
        let mut delay = Duration::from_millis(100);
        loop {
            match ledger::charge(
                &relay.charge_pool,
                std::slice::from_ref(&report),
                &relay.zone,
            )
            .await
            {
                Ok(outcome) => break outcome,
                Err(_) => {
                    tracing::warn!("retrying realtime charge after database error");
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(1));
                }
            }
        }
    };
    let outcome = tokio::time::timeout(Duration::from_secs(10), attempt)
        .await
        .inspect_err(|_| {
            tracing::error!("realtime charge could not be confirmed within ten seconds");
        })?;
    if outcome.unmatched > 0 {
        return Err("unmatched realtime charge".into());
    }
    // One claimed socket submits each response id once. A duplicate here is a
    // retry of that submission whose commit succeeded without an acknowledgement.
    if outcome.duplicates == 1 {
        relay.metrics.count_spending(&ledger::ChargedRequest {
            owners,
            model: Some(relay.model.clone()),
            cost_nanos: report.cost_nanos,
            input_tokens: report.input_tokens,
            output_tokens: report.output_tokens,
        });
    }
    for request in outcome.requests {
        relay.metrics.count_spending(&request);
    }
    Ok(())
}

fn usage(session: &str, response: &Value, (input, output): (u64, u64)) -> Option<Report> {
    let id = response["id"].as_str()?;
    if id.is_empty() {
        return None;
    }
    // Keep arbitrary provider identifiers out of index keys and audit output.
    use sha2::Digest;
    let digest = sha2::Sha256::digest(id.as_bytes());
    use std::fmt::Write;
    let mut request_id = format!("{session}:");
    for byte in digest {
        write!(&mut request_id, "{byte:02x}").ok()?;
    }
    let counts = &response["usage"];
    let incoming = counts["input_tokens"].as_u64()?;
    let outgoing = counts["output_tokens"].as_u64()?;
    // Millionths of a dollar per million tokens to billionths of a dollar, rounded once.
    let value = u128::from(input) * u128::from(incoming);
    let total = value.checked_add(u128::from(output) * u128::from(outgoing))?;
    Some(Report {
        request_id,
        cost_nanos: i64::try_from(total.checked_add(500)? / 1000).ok()?,
        input_tokens: Some(incoming.try_into().ok()?),
        output_tokens: Some(outgoing.try_into().ok()?),
        source: PriceSource::PriceList,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn session_duration_must_be_positive_and_can_exceed_one_hour() {
        let settings = |seconds: u32| {
            toml::from_str::<Settings>(&format!(
                "endpoint = 'ws://mock'\nmodel = 'chat'\nprovider = 'custom'\nmax_seconds = {seconds}"
            ))
        };
        assert!(settings(0).is_err());
        assert_eq!(settings(7200).expect("two hours").max_seconds.get(), 7200);
    }

    #[test]
    fn completed_usage_requires_an_id_and_both_counts_and_rounds_once() {
        let mut event = json!({"id":"r","usage":{"input_tokens":1,"output_tokens":1}});
        let charge = usage("session", &event, (250, 250)).expect("complete");
        assert_eq!(charge.cost_nanos, 1);
        assert_eq!(charge.request_id.len(), "session:".len() + 64);
        event["id"] = json!("x".repeat(4096));
        let long = usage("session", &event, (250, 250)).expect("long id");
        assert_ne!(charge.request_id, long.request_id);
        assert_eq!(long.request_id.len(), charge.request_id.len());
        for invalid in [json!(-1), json!(null), json!(1.2), json!("1")] {
            event["usage"]["input_tokens"] = invalid;
            assert!(usage("session", &event, (250, 250)).is_none());
        }
        event["usage"]["input_tokens"] = json!(1);
        event["id"] = json!("");
        assert!(usage("session", &event, (250, 250)).is_none());
    }
}
