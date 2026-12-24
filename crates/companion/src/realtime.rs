//! Live voice through a private WebSocket backend. Each completed response is charged
//! against the approved session before its completion is returned to the caller.
use crate::{
    Error,
    check::{
        identity::{Api, Caller, CallerKind, key_caller},
        pipeline::Refusal,
    },
    config::Config,
    ledger::{self, Report, Usage},
    metrics::{Metrics, Stage},
    period::Zone,
    prices::PriceCatalog,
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
    collections::BTreeSet,
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::sync::watch;
use tokio_tungstenite::{connect_async, tungstenite::Message as Upstream};

#[derive(Clone, Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default)]
    pub endpoint: String,
    #[serde(default)]
    pub model: String,
    #[serde(default = "default_max_seconds")]
    pub max_seconds: std::num::NonZeroU32,
}

/// One hour.
fn default_max_seconds() -> std::num::NonZeroU32 {
    std::num::NonZeroU32::MIN.saturating_add(3_599)
}

impl Settings {
    pub fn checked(&self) -> Result<reqwest::Url, Error> {
        // The parser's message can quote the URL, so it is not passed on.
        let mut url = reqwest::Url::parse(&self.endpoint).map_err(|error| {
            // The parser's reasons do not quote the address.
            format!("live_voice.endpoint must be a ws:// URL; it is missing or not one: {error}")
        })?;
        if url.scheme() != "ws"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || !crate::config::is_model_name(&self.model)
        {
            return Err(
                "live_voice.model must name a routed model, and live_voice.endpoint must be a \
                 private ws:// URL without credentials, query, or fragment"
                    .into(),
            );
        }
        url.query_pairs_mut().append_pair("model", &self.model);
        Ok(url)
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
    prices: Arc<PriceCatalog>,
    model: String,
    duration: Duration,
}

pub(crate) fn router(
    config: &Config,
    prices: Arc<PriceCatalog>,
    services: (
        Arc<std::sync::OnceLock<crate::audit::AuditLog>>,
        deadpool_postgres::Pool,
    ),
    zone: Zone,
    metrics: Arc<Metrics>,
    stop: watch::Receiver<bool>,
    active: tokio::sync::mpsc::Sender<()>,
) -> Result<Router, Error> {
    let Some(settings) = &config.live_voice else {
        return Ok(Router::new());
    };
    let url = settings.checked()?;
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
        prices,
        model: settings.model.clone(),
        duration: Duration::from_secs(settings.max_seconds.get().into()),
    };
    Ok(Router::new()
        .route("/v1/realtime", get(upgrade))
        .with_state(relay))
}

const WRITE_LIMIT: Duration = Duration::from_secs(5);
async fn upgrade(
    State(relay): State<Relay>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    // Another instance can have checked the upgrade while this one is still starting.
    if relay.audit.get().is_none() {
        return Ok(crate::http::starting());
    }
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
    Ok(ws.on_upgrade(move |mut client| async move {
        let mut stop = relay.stop.clone();
        let mut delivered = std::collections::HashSet::new();
        tokio::select! {
            biased;
            _ = stop.wait_for(|value| *value) => {},
            _ = tokio::time::sleep_until(deadline) => {},
            result = session.run(&relay, &mut client, &mut backend, &mut delivered) => {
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
        // Limit socket reads, but allow any charge already read to finish committing.
        let until = tokio::time::Instant::now() + WRITE_LIMIT;
        while let Ok(Some(Ok(frame))) = tokio::time::timeout_at(until, backend.next()).await {
            if let Upstream::Text(text) = frame
                && let Ok(event) = serde_json::from_str::<Value>(&text)
                && event["type"] == "response.done"
                && let Some(report) = usage(&session.id, &event["response"])
                && delivered.insert(report.request_id.clone())
                && charge(&relay, report).await.is_err()
            {
                tracing::error!("failed to record final realtime response");
            }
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
        let row = client
            .query_opt(
                "WITH approved AS (
            SELECT a.request_id, a.user_id, a.team_id, a.org_id, a.recorded_at, s.budget_ids,
                   s.caller_kind, s.roles, s.model_group, s.policy_version, s.policy_reason
            FROM audit_log a JOIN audit_log s ON s.request_id=a.request_id
            WHERE a.point='gateway' AND a.allowed AND a.action='realtime' AND a.request_id=$1
              AND a.model=$2 AND a.recorded_at > now()-interval '15 seconds'
              AND s.point='server' AND s.allowed AND s.action=a.action
              AND s.server_label='realtime' AND s.model=a.model
            ORDER BY s.id DESC LIMIT 1
        ), claimed AS (
            INSERT INTO realtime_sessions (request_id) SELECT request_id FROM approved
            ON CONFLICT DO NOTHING RETURNING request_id
        )
        SELECT a.user_id, a.team_id, a.org_id, floor(extract(epoch FROM a.recorded_at))::bigint,
               a.budget_ids, a.caller_kind, ARRAY(SELECT jsonb_array_elements_text(a.roles)),
               a.model_group, a.policy_version, a.policy_reason
        FROM approved a JOIN claimed USING (request_id)",
                &[&id, &self.model],
            )
            .await?;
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

/// A database read of a session check, which may not hold the session longer than this.
async fn bounded<T, E: Into<Error>>(
    read: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, Error> {
    tokio::time::timeout(Duration::from_secs(3), read)
        .await?
        .map_err(Into::into)
}

fn budgets_changed() -> Refusal {
    Refusal::new(
        409,
        "budget_changed",
        "Budgets changed. Reconnect to start a new session.",
        "budget period or membership changed",
    )
}

fn key_changed() -> Refusal {
    Refusal::new(
        409,
        "key_changed",
        "This API key's team, organization or roles changed. Reconnect to start a new session.",
        "the API key's team, organization or roles changed",
    )
}

impl Session {
    /// What now stops the session's caller: a blocked user or team; a key that was revoked or
    /// blocked, has expired or may no longer use models; and a key moved to another team or
    /// organization, or given other roles. The access rules were asked about the key as it was,
    /// and its responses are charged to the owners it had.
    async fn caller_refusal(&self, r: &Relay) -> Result<Option<Refusal>, Error> {
        let Some(user) = self.owners.user.as_deref() else {
            return Ok(None);
        };
        // A blocked user or team, whichever way the caller signed in. Read before the key: a
        // block of a key that commits between the two reads is then still named as the key's.
        let caller = Caller {
            kind: CallerKind::Token,
            user: Some(user.to_owned()),
            team: self.owners.team.clone(),
            org: self.owners.org.clone(),
            roles: Vec::new(),
        };
        let standing = crate::callers::standing(&r.pool, &caller).await?;
        // The order roles are saved in means nothing to the access rules.
        let held = |roles: &[String]| roles.iter().cloned().collect::<BTreeSet<_>>();
        if let Some(key) = crate::keys::by_id(&r.pool, user).await? {
            let (now, refusal) = key_caller(key, Api::Model);
            if refusal.is_some() {
                return Ok(refusal);
            }
            if now.team != self.owners.team
                || now.org != self.owners.org
                || self.approval.roles.as_deref().map(held) != Some(held(&now.roles))
            {
                return Ok(Some(key_changed()));
            }
        }
        Ok(standing.refusal())
    }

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

    async fn refusal(&self, r: &Relay) -> Result<(Option<Refusal>, Vec<i64>), (Stage, Error)> {
        let now = ledger::epoch_seconds(SystemTime::now());
        let budgets = bounded(ledger::budgets_for(&r.pool, &self.owners, now, &r.zone))
            .await
            .map_err(|error| (Stage::Budget, error))?;
        let ids = budgets.iter().map(|b| b.id).collect();
        let caller = bounded(self.caller_refusal(r))
            .await
            .map_err(|error| (Stage::Identity, error))?;
        if let Some(refusal) = caller {
            return Ok((Some(refusal), ids));
        }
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
        Ok(((!unchanged).then(budgets_changed), ids))
    }

    async fn checked_refusal(
        &self,
        relay: &Relay,
    ) -> Result<Option<crate::check::pipeline::Refusal>, Error> {
        let started = std::time::Instant::now();
        use crate::metrics::{CheckOutcome, Point};
        let (decision, ids, outcome) = match self.refusal(relay).await {
            Ok((decision, ids)) => (decision, Some(ids), CheckOutcome::Refused),
            Err((stage, error)) => {
                tracing::warn!(
                    stage = stage.name(),
                    error = %crate::db::describe_any(&error),
                    request_id = %self.id,
                    "a check of an open realtime session failed; ending it"
                );
                relay.metrics.count_stage_error(stage);
                (
                    Some(Refusal::failed(&format!(
                        "the realtime {} check failed",
                        stage.name()
                    ))),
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

    /// Once upgraded, send the same refusal details as an HTTP error before closing.
    async fn stop_if_refused(&self, relay: &Relay, client: &mut WebSocket) -> Result<bool, Error> {
        let Some(refusal) = self.checked_refusal(relay).await? else {
            return Ok(false);
        };
        let mut event = refusal.body;
        event["type"] = "error".into();
        tokio::time::timeout(
            WRITE_LIMIT,
            client.send(Message::Text(event.to_string().into())),
        )
        .await??;
        Ok(true)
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
                _ = &mut tick => {
                    if self.stop_if_refused(r, client).await? { break; }
                    // Schedule from completion so a slow read cannot keep winning.
                    tick.as_mut().reset(tokio::time::Instant::now() + Duration::from_secs(1));
                },
                message = backend.next() => match message.transpose()? {
                    Some(Upstream::Text(text)) => {
                        let mut event: Value = serde_json::from_str(&text)?;
                        if event["type"] == "error"
                            && let Some((id, original)) = &pending
                            && event["error"]["event_id"].as_str() == Some(id.as_str()) {
                            event["error"]["event_id"] = original.clone();
                            pending = None;
                        }
                        let done = event["type"] == "response.done";
                        if done {
                            let report = usage(&self.id, &event["response"])
                                .ok_or("invalid realtime usage")?;
                            // Finish recording received usage even if the socket times out.
                            if !delivered.insert(report.request_id.clone()) { continue; }
                            charge(r, report).await?;
                            pending = None;
                        }
                        // A failed balance read must close the session without withholding paid output.
                        tokio::time::timeout(WRITE_LIMIT, client.send(Message::Text(event.to_string().into()))).await??;
                        if done && self.stop_if_refused(r, client).await? { break }
                    }
                    Some(Upstream::Ping(_) | Upstream::Pong(_)) => {},
                    _ => break,
                },
                message = client.recv() => match message.transpose()? {
                    Some(Message::Text(text)) => {
                        let mut event: Value = serde_json::from_str(&text)?;
                        match event["type"].as_str() {
                            Some("response.create") if pending.is_none() && !self.stop_if_refused(r, client).await? => {
                                // Only an error tied to this create may release its slot.
                                let id = crate::check::pipeline::new_request_id()?;
                                let original = event["event_id"].clone();
                                if !original.is_null() && !original.is_string(){ break; }
                                event["event_id"] = Value::String(id.clone());
                                pending = Some((id, original));
                            },
                            Some("conversation.item.create" | "input_audio_buffer.append" |
                                "input_audio_buffer.commit" | "input_audio_buffer.clear" | "response.cancel") => {},
                            _ => break,
                        }
                        // Forward the parsed object so duplicate keys cannot change its meaning.
                        tokio::time::timeout(WRITE_LIMIT, backend.send(Upstream::Text(event.to_string().into()))).await??;
                    }
                    Some(Message::Ping(_) | Message::Pong(_)) => {},
                    _ => break,
                },
            }
        }
        Ok(())
    }
}

/// Bound how long the socket waits. Dropping the handle leaves the accepted response
/// with its writer, which also holds the shutdown channel until the charge completes.
async fn charge(relay: &Relay, report: Report) -> Result<(), Error> {
    let writer = tokio::spawn(record(relay.clone(), report));
    tokio::time::timeout(WRITE_LIMIT, writer).await??
}

async fn record(relay: Relay, report: Report) -> Result<(), Error> {
    // A retry uses the same response key, including after an uncertain commit.
    let mut delay = Duration::from_millis(100);
    let outcome = loop {
        match ledger::charge(
            &relay.charge_pool,
            &relay.prices,
            std::slice::from_ref(&report),
            &relay.zone,
        )
        .await
        {
            Ok(outcome) => break outcome,
            Err(_) => {
                tracing::warn!(request_id = %report.request_id, "retrying realtime charge after database error");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(WRITE_LIMIT);
            }
        }
    };
    if outcome.unmatched > 0 {
        return Err("unmatched realtime charge".into());
    }
    crate::charging::observe_charges(&relay.metrics, &outcome.requests);
    Ok(())
}

fn usage(session: &str, response: &Value) -> Option<Report> {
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
    let count = |value: &Value| value.as_i64().filter(|n| *n >= 0);
    let optional = |value: &Value| {
        if value.is_null() {
            Some(None)
        } else {
            count(value).map(Some)
        }
    };
    let input = &counts["input_token_details"];
    let output = &counts["output_token_details"];
    // The ledger splits out cached tokens before pricing each remaining input modality.
    let total_input = count(&counts["input_tokens"])?;
    let cache_read = optional(&input["cached_tokens"])?;
    // Without a complete cache breakdown, an unknown cached token could belong
    // to any unspecified input kind. Price only the guaranteed uncached minimum
    // for each kind. The ledger records the ambiguous remainder as unpriced.
    let audio = optional(&input["audio_tokens"])?;
    let image = optional(&input["image_tokens"])?;
    let text = total_input
        .checked_sub(audio.unwrap_or_default())?
        .checked_sub(image.unwrap_or_default())?;
    let totals = [text, audio.unwrap_or_default(), image.unwrap_or_default()];
    let details = &input["cached_tokens_details"];
    let cached = [
        optional(&details["text_tokens"])?,
        optional(&details["audio_tokens"])?,
        optional(&details["image_tokens"])?,
    ];
    let mut unknown = cache_read.unwrap_or_default();
    if unknown > total_input {
        return None;
    }
    for (total, known) in totals.into_iter().zip(cached) {
        let n = known.unwrap_or_default();
        if n > total || n > unknown {
            return None;
        }
        unknown -= n;
    }
    let uncached = std::array::from_fn(|i| (totals[i] - cached[i].unwrap_or(unknown)).max(0));
    let [text_count, audio_count, image_count] = uncached;
    let unsplit_input =
        total_input - cache_read.unwrap_or_default() - text_count - audio_count - image_count;
    if unsplit_input < 0 {
        return None;
    }
    Some(Report {
        request_id,
        usage: Usage {
            input_tokens: Some(total_input),
            output_tokens: Some(count(&counts["output_tokens"])?),
            cache_read,
            unsplit_input,
            input_audio: audio.map(|_| audio_count),
            input_image: image.map(|_| image_count),
            output_audio: optional(&output["audio_tokens"])?,
            served_model: response["model"].as_str().map(str::to_owned),
            status: Some(
                if response["status"]
                    .as_str()
                    .is_none_or(|status| status == "completed")
                {
                    200
                } else {
                    500
                },
            ),
            ..Usage::default()
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn audio_already_in_the_cache_is_only_charged_as_cached_input() {
        let mut response = json!({"id":"response", "usage":{
            "input_tokens":20, "output_tokens":15,
            "input_token_details":{"cached_tokens":8,"audio_tokens":12,"cached_tokens_details":{"audio_tokens":6}},
            "output_token_details":{"audio_tokens":10}
        }});
        let report = usage("session", &response).expect("valid voice usage");
        assert_eq!(report.usage.input_audio, Some(6));
        assert_eq!(report.usage.cache_read, Some(8));
        assert_eq!(report.usage.output_audio, Some(10));
        response["usage"]["input_token_details"]["cached_tokens_details"] = Value::Null;
        let mixed = usage("session", &response).expect("mixed input with aggregate cache");
        assert_eq!(mixed.usage.input_audio, Some(4));
        assert_eq!(mixed.usage.unsplit_input, 8);
        response["usage"]["input_tokens"] = json!(12);
        assert_eq!(
            usage("session", &response)
                .expect("aggregate cache")
                .usage
                .input_audio,
            Some(4)
        );
    }
}
