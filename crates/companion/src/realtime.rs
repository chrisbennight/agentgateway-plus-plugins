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
    pub max_seconds: u32,
}

#[derive(Clone)]
struct Relay {
    pool: deadpool_postgres::Pool,
    zone: Zone,
    metrics: Arc<Metrics>,
    stop: watch::Receiver<bool>,
    endpoint: String,
    rates: (u64, u64),
    version: String,
    model: String,
    duration: Duration,
}

pub(crate) fn router(
    config: &Config,
    prices: &Prices,
    pool: deadpool_postgres::Pool,
    zone: Zone,
    metrics: Arc<Metrics>,
    stop: watch::Receiver<bool>,
) -> Result<Router, Error> {
    let Some(settings) = &config.realtime else {
        return Ok(Router::new());
    };
    let mut url = reqwest::Url::parse(&settings.endpoint)?;
    if url.scheme() != "ws"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !(1..=3600).contains(&settings.max_seconds)
        || !config.model_routes()?.contains_key(&settings.model)
    {
        return Err("realtime requires a private ws endpoint without credentials, query or fragment, a routed model and 1 to 3600 seconds".into());
    }
    url.query_pairs_mut().append_pair("model", &settings.model);
    let rates = prices
        .realtime_rates(&settings.model, &settings.provider)
        .ok_or("realtime requires input and output rates")?;
    let relay = Relay {
        pool,
        zone,
        metrics,
        stop,
        endpoint: url.to_string(),
        rates,
        model: settings.model.clone(),
        version: prices.version().ok_or("missing price version")?.into(),
        duration: Duration::from_secs(settings.max_seconds.into()),
    };
    Ok(Router::new()
        .route("/v1/realtime", get(upgrade))
        .with_state(relay))
}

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
    let session = relay
        .claim(&id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::FORBIDDEN)?;
    if !session
        .available(&relay)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    let (backend, _) = tokio::time::timeout(Duration::from_secs(5), connect_async(&relay.endpoint))
        .await
        .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    let deadline = tokio::time::Instant::now() + relay.duration;
    Ok(ws
        .max_message_size(LIMIT)
        .max_frame_size(LIMIT)
        .on_upgrade(move |mut client| async move {
            let mut stop = relay.stop.clone();
            tokio::select! {
                biased;
                _ = stop.changed() => {},
                _ = tokio::time::sleep_until(deadline) => {},
                result = session.run(&relay, &mut client, backend) => {
                    if result.is_err() {
                        tracing::warn!("closing realtime session after relay or accounting error");
                    }
                },
            }
            // Drop the socket even if the peer stops reading the close frame.
            let _ = tokio::time::timeout(
                Duration::from_millis(200),
                client.send(Message::Close(None)),
            )
            .await;
        }))
}

struct Session {
    id: String,
    owners: ledger::Owners,
    start: i64,
}
impl Relay {
    async fn claim(&self, id: &str) -> Result<Option<Session>, Error> {
        let client = self.pool.get().await?;
        let row=client.query_opt("WITH approved AS (SELECT a.* FROM audit_log a
 WHERE a.point='gateway' AND a.allowed AND a.action='realtime' AND a.request_id=$1
 AND a.model=$2 AND a.recorded_at > now()-interval '15 seconds'
 AND EXISTS (SELECT 1 FROM audit_log s WHERE s.point='server' AND s.allowed AND s.action=a.action
 AND s.server_label='realtime' AND s.request_id=a.request_id AND s.model=a.model AND s.price_version=$3)
 ),
 claimed AS (INSERT INTO realtime_sessions SELECT request_id FROM approved ON CONFLICT DO NOTHING RETURNING request_id)
 SELECT a.user_id,a.team_id,a.org_id,floor(extract(epoch FROM a.recorded_at))::bigint FROM approved a JOIN claimed USING (request_id)",&[&id,&self.model,&self.version]).await?;
        let Some(row) = row else { return Ok(None) };
        Ok(Some(Session {
            id: id.into(),
            owners: ledger::Owners {
                user: row.try_get(0)?,
                team: row.try_get(1)?,
                org: row.try_get(2)?,
            },
            start: row.try_get(3)?,
        }))
    }
}

impl Session {
    async fn available(&self, r: &Relay) -> Result<bool, Error> {
        let now = ledger::epoch_seconds(SystemTime::now());
        let budgets = ledger::budgets_for(&r.pool, &self.owners, now, &r.zone).await?;
        Ok(budgets
            .iter()
            .all(|b| !b.used_up() && b.period_start <= self.start))
    }

    async fn run(
        &self,
        r: &Relay,
        client: &mut WebSocket,
        mut backend: tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    ) -> Result<(), Error> {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        let mut pending = false;
        loop {
            tokio::select! {
                _ = tick.tick() => if !self.available(r).await? { break },
                message = client.recv() => match message.transpose()? {
                    Some(Message::Text(text)) => {
                        let event: Value = serde_json::from_str(&text)?;
                        match event["type"].as_str() {
                            Some("response.create") if !pending && self.available(r).await? => pending = true,
                            Some("conversation.item.create" | "input_audio_buffer.append" |
                                "input_audio_buffer.commit" | "input_audio_buffer.clear" | "response.cancel") => {},
                            _ => break,
                        }
                        // Forward the parsed object so duplicate keys cannot change its meaning.
                        backend.send(Upstream::Text(event.to_string().into())).await?;
                    }
                    Some(Message::Ping(_) | Message::Pong(_)) => {},
                    _ => break,
                },
                message = backend.next() => match message.transpose()? {
                    Some(Upstream::Text(text)) => {
                        let event: Value = serde_json::from_str(&text)?;
                        let done = event["type"] == "response.done";
                        if done {
                            let report = usage(&self.id, &event["response"], r.rates)
                                .ok_or("invalid realtime usage")?;
                            // Finish recording received usage even if the socket times out.
                            if tokio::spawn(record(r.clone(), report)).await?? {
                                pending = false;
                            } else {
                                // A duplicate must not unlock another response.
                                continue;
                            }
                        }
                        client.send(Message::Text(text.to_string().into())).await?;
                        if done && !self.available(r).await? { break }
                    }
                    Some(Upstream::Ping(_) | Upstream::Pong(_)) => {},
                    _ => break,
                }
            }
        }
        Ok(())
    }
}

async fn record(relay: Relay, report: Report) -> Result<bool, Error> {
    let outcome = ledger::charge(&relay.pool, &[report], &relay.zone).await?;
    if outcome.unmatched > 0 {
        return Err("unmatched realtime charge".into());
    }
    for request in outcome.requests {
        relay.metrics.count_spending(&request);
    }
    Ok(outcome.charged == 1)
}

fn usage(session: &str, response: &Value, (input, output): (u64, u64)) -> Option<Report> {
    let id = response["id"].as_str()?;
    if id.is_empty() || id.len() > 256 || id.contains(char::is_control) {
        return None;
    }
    let counts = &response["usage"];
    let incoming = counts["input_tokens"].as_u64()?;
    let outgoing = counts["output_tokens"].as_u64()?;
    // Millionths of a dollar per million tokens to billionths of a dollar, rounded once.
    let value = u128::from(input) * u128::from(incoming);
    let total = value.checked_add(u128::from(output) * u128::from(outgoing))?;
    Some(Report {
        request_id: format!("{session}:{id}"),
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
    fn completed_usage_requires_an_id_and_both_counts_and_rounds_once() {
        let mut event = json!({"id":"r","usage":{"input_tokens":1,"output_tokens":1}});
        let charge = usage("session", &event, (250, 250)).expect("complete");
        assert_eq!(charge.cost_nanos, 1);
        assert_eq!(charge.request_id, "session:r");
        for invalid in [json!(-1), json!(null), json!(1.2), json!("1")] {
            event["usage"]["input_tokens"] = invalid;
            assert!(usage("session", &event, (250, 250)).is_none());
        }
        event["usage"]["input_tokens"] = json!(1);
        event["id"] = json!("");
        assert!(usage("session", &event, (250, 250)).is_none());
    }
}
