//! Dollar budgets through the running stack, with budget settings of the test's own and a second
//! agentgateway instance: budgets per user, team, and organization, overlapping hourly and weekly
//! budgets, periods in a time zone other than UTC, a custom period that resets in real time,
//! overspend under a burst across two gateways, and the spending metrics.

use std::time::Duration;

use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::provider::IdentityProvider;
use crate::{
    Credential, EXAMPLE_API_KEY, Stack, client, made_up_api_key, repository, write_config,
};

/// India: five and a half hours ahead of UTC all year, so its hours start at half past in UTC
/// and its days at 18:30 UTC.
const ZONE: &str = "Asia/Kolkata";
const ZONE_OFFSET: i64 = 5 * 3_600 + 1_800;

/// The custom period of the `batch` team: 30 seconds, counted from local midnight of
/// 2026-01-01 (2025-12-31T18:30:00Z).
const CUSTOM_LENGTH: i64 = 30;
const CUSTOM_ANCHOR: i64 = 1_767_205_800;

/// What one chat costs at the example's price: 11 input tokens at $0.15 and 7 output tokens at
/// $0.60 per million, in nano-dollars.
const CHAT_NANOS: i64 = 5_850;

/// What one KServe inference call costs at the example's price per request, $0.000001, in
/// nano-dollars.
const INFER_NANOS: i64 = 1_000;

/// The burst team's daily limit, in nano-dollars ($0.0001, a little over 17 chats).
const BURST_LIMIT_NANOS: i64 = 100_000;

/// The budget settings of this test, in place of the example's.
fn budget_settings() -> String {
    format!(
        r#"[budgets]
time_zone = "{ZONE}"

# Every new user: $0.00001 an hour (two chats use it up) and $0.00002 a week (four chats).
[[budgets.defaults]]
owner = "user"
period = "hour"
limit = "0.00001"

[[budgets.defaults]]
owner = "user"
period = "week"
limit = "0.00002"

# The batch API key's team: one chat uses up each 30-second period.
[[budgets.initial]]
owner = "team"
id = "batch"
period = "custom"
length = "30s"
start = "2026-01-01T00:00:00"
limit = "0.000005"

# dave and carol's organization: one chat uses up each day.
[[budgets.initial]]
owner = "organization"
id = "globex"
period = "day"
limit = "0.000005"

# The burst API key's team, for the burst across both gateways.
[[budgets.initial]]
owner = "team"
id = "burst"
period = "day"
limit = "0.0001"
"#
    )
}

/// Sends a chat or a KServe inference through `gateway` with `credential`, and returns the
/// status, the `retry-after` header, and the JSON body (null if the body is not JSON).
async fn send(
    gateway: &str,
    credential: &Credential<'_>,
    kserve: bool,
) -> (StatusCode, Option<i64>, Value) {
    let (path, body) = if kserve {
        (
            "/v2/models/fraud-detector/infer",
            json!({"inputs": [{
                "name": "input-0", "shape": [3], "datatype": "FP32", "data": [1.5, 2.0, -0.25],
            }]}),
        )
    } else {
        (
            "/v1/chat/completions",
            json!({"model": "general-chat", "messages": [{"role": "user", "content": "Hi"}]}),
        )
    };
    let response = credential
        .add_to(client().post(format!("http://{gateway}{path}")))
        .json(&body)
        .send()
        .await
        .expect("the gateway answers");
    let status = response.status();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok()?.parse().ok());
    let body = response.json().await.unwrap_or(Value::Null);
    (status, retry_after, body)
}

/// Sends one request that must be allowed.
async fn allowed(gateway: &str, credential: &Credential<'_>, kserve: bool, what: &str) {
    let (status, _, body) = send(gateway, credential, kserve).await;
    assert_eq!(status, StatusCode::OK, "{what}: {body}");
}

/// Sends one request that must be refused for a used-up budget of `owner` and `period`, and
/// returns the seconds until it resets and when, as the refusal says.
async fn refused(
    gateway: &str,
    credential: &Credential<'_>,
    kserve: bool,
    (owner, period): (&str, &str),
    what: &str,
) -> (i64, String) {
    let (status, retry_after, body) = send(gateway, credential, kserve).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{what}: {body}");
    let budget = &body["error"]["budget"];
    assert_eq!(body["error"]["type"], "budget_exceeded", "{what}: {body}");
    assert_eq!(budget["owner"], owner, "{what}: {body}");
    assert_eq!(budget["period"], period, "{what}: {body}");
    let message = body["error"]["message"].as_str().expect("a message");
    assert!(
        message.starts_with(&format!("The {owner} budget of $")),
        "{what}: {message}"
    );
    let resets_at = budget["resets_at"]
        .as_str()
        .expect("a reset time")
        .to_owned();
    assert!(message.contains(&resets_at), "{what}: {message}");
    assert!(
        resets_at.ends_with("+05:30"),
        "the reset is shown in the configured time zone: {resets_at}"
    );
    let retry_after = retry_after.expect("a retry-after header");
    assert!(retry_after > 0, "{what}: {retry_after}");
    (retry_after, resets_at)
}

fn now() -> i64 {
    i64::try_from(crate::now()).expect("a time")
}

/// Waits until `count` requests are charged in all.
async fn charged(stack: &Stack, count: i64) {
    let mut found = String::new();
    for _ in 0..120 {
        found = stack.sql("SELECT count(*) FROM charges");
        if found.trim() == count.to_string() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("expected {count} charges, found {found}");
}

/// What the users' budgets of `period` (`hour` or `week`) have spent in the current period, as
/// Postgres's own time zone rules place it in India; one user spends at a time in this test.
fn user_spent(stack: &Stack, period: &str) -> String {
    stack
        .sql(&format!(
            "SELECT coalesce(sum(u.spent_nanos), 0) FROM budget_usage u \
             JOIN budgets b ON b.id = u.budget_id \
             WHERE b.owner_kind = 'user' AND b.period_kind = '{period}' \
               AND u.period_start = date_trunc('{period}', now() AT TIME ZONE '{ZONE}') \
                                    AT TIME ZONE '{ZONE}'"
        ))
        .trim()
        .to_owned()
}

/// Moves the users' hourly spending one hour into the past, as if the hour had ended: the
/// current hour's row becomes the previous hour's. The weekly rows are left alone.
fn end_the_hour(stack: &Stack) {
    stack.sql(
        "UPDATE budget_usage SET period_start = period_start - interval '1 hour' \
         WHERE budget_id IN (SELECT id FROM budgets \
                             WHERE owner_kind = 'user' AND period_kind = 'hour')",
    );
}

/// Waits, if needed, so that the next `margin` seconds do not cross the start of an hour in the
/// configured time zone; days and weeks there start on such an hour too.
async fn clear_of_an_hour_boundary(margin: i64) {
    let into_hour = (now() + ZONE_OFFSET).rem_euclid(3_600);
    let left = 3_600 - into_hour;
    if left < margin {
        tokio::time::sleep(Duration::from_secs(
            u64::try_from(left + 2).expect("positive"),
        ))
        .await;
    }
}

/// The whole stack with the test's budget settings and a second agentgateway: every budget
/// criterion, end to end.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds and starts the whole Compose stack; run with the compose CI job"]
async fn dollar_budgets_follow_their_owners_periods_and_time_zone() {
    crate::assert_compose_runs_the_pinned_agentgateway_image();
    let mut stack = Stack::new("budgets");

    // Two API keys, for the teams batch and burst; only their hashes are written.
    let (batch_key, batch_digest) = made_up_api_key();
    let (burst_key, burst_digest) = made_up_api_key();
    let example = std::fs::read_to_string(repository().join("examples/agentgateway/config.yaml"))
        .expect("the example configuration");
    assert!(example.contains(EXAMPLE_API_KEY), "the placeholder API key");
    // The checks get three seconds instead of the example's 600 ms: fifty concurrent requests
    // on a small CI machine can take longer than 600 ms to check, and agentgateway then refuses
    // them itself. This test measures what the budget lets through, not how fast the checks are
    // (the benchmark measures that), so a timeout would only make it fail for the wrong reason.
    assert_eq!(
        example.matches("requestTimeout: 600ms").count(),
        1,
        "one shared check timeout"
    );
    let example = example.replacen("requestTimeout: 600ms", "requestTimeout: 3s", 1);
    let gateway_config = write_config(
        &stack.project,
        "gateway",
        &example.replacen(
            EXAMPLE_API_KEY,
            &format!(
                "keyHash: sha256:{batch_digest}\n        metadata:\n          name: batch-job\n          \
                 team: batch\n      - keyHash: sha256:{burst_digest}\n        metadata:\n          \
                 name: burst-job\n          team: burst"
            ),
            1,
        ),
    );
    stack.gateway_config = Some(gateway_config);

    // The example companion settings with this test's budgets in place of the example's.
    let settings = std::fs::read_to_string(repository().join("examples/companion/companion.toml"))
        .expect("the example settings");
    let (before, _) = settings
        .split_once("[budgets]")
        .expect("the example settings have a budget section");
    let settings_path = write_config(
        &stack.project,
        "companion",
        &format!("{before}{}", budget_settings()),
    );
    let pinned = std::fs::read_to_string(repository().join("deploy/agentgateway.image"))
        .expect("deploy/agentgateway.image");
    // The second agentgateway loads the same copy the configuration check approved as the first.
    let override_text = format!(
        "services:\n\
         \x20 postgres:\n\
         \x20   command: [\"postgres\", \"-c\", \"track_commit_timestamp=on\"]\n\
         \x20 companion:\n\
         \x20   volumes:\n\
         \x20     - type: bind\n\
         \x20       source: {settings}\n\
         \x20       target: /etc/companion/companion.toml\n\
         \x20       read_only: true\n\
         \x20 agentgateway-2:\n\
         \x20   image: {image}\n\
         \x20   command: [\"--file\", \"/etc/agentgateway/approved/config.yaml\"]\n\
         \x20   volumes:\n\
         \x20     - approved-gateway-config:/etc/agentgateway/approved:ro\n\
         \x20     - probe:/probe:ro\n\
         \x20   secrets:\n\
         \x20     - source: keycloak-client-secret\n\
         \x20       target: /etc/agentgateway/secrets/keycloak-client-secret\n\
         \x20   ports:\n\
         \x20     - 127.0.0.1:0:3000\n\
         \x20   networks: [edge, gateway-private, model-private]\n\
         \x20   healthcheck:\n\
         \x20     test: [\"CMD\", \"/probe/busybox\", \"wget\", \"-q\", \"-O\", \"/dev/null\", \"http://127.0.0.1:15021/healthz/ready\"]\n\
         \x20     interval: 2s\n\
         \x20     timeout: 3s\n\
         \x20     retries: 30\n\
         \x20   depends_on:\n\
         \x20     agentgateway:\n\
         \x20       condition: service_healthy\n",
        settings = settings_path.display(),
        image = pinned.trim(),
    );
    stack.override_file = Some(write_config(&stack.project, "override", &override_text));
    stack.build_and_pull();
    stack.compose_ok(&["up", "--wait", "--wait-timeout", "600"]);
    let gateway = stack.published("agentgateway", "3000");
    let second_gateway = stack.published("agentgateway-2", "3000");
    let provider = IdentityProvider::discover(&stack).await;
    let alice_token = provider.user_token("alice").await;
    let alice = Credential::Token(&alice_token);
    let dave_token = provider.user_token("dave").await;
    let dave = Credential::Token(&dave_token);

    // The scenarios below take about two minutes and must not see a real hour, day, or week
    // end in India.
    clear_of_an_hour_boundary(240).await;

    // alice (team ml-platform and organization acme, neither with a budget here) received the
    // default user budgets when first seen: $0.00001 an hour and $0.00002 a week.
    allowed(&gateway, &alice, false, "alice's first chat").await;
    allowed(&gateway, &alice, false, "alice's second chat").await;
    charged(&stack, 2).await;
    assert_eq!(user_spent(&stack, "hour"), (2 * CHAT_NANOS).to_string());
    assert_eq!(user_spent(&stack, "week"), (2 * CHAT_NANOS).to_string());
    // The hourly budget is used up: chat and KServe inference are both refused, and the
    // refusal names the hour, which ends at the top of an hour in India (half past in UTC).
    let (wait, resets_at) = refused(&gateway, &alice, false, ("user", "hour"), "chat").await;
    assert!(resets_at.ends_with(":00:00+05:30"), "{resets_at}");
    assert!(wait <= 3_600, "{wait}");
    assert!(
        (now() + wait + ZONE_OFFSET).rem_euclid(3_600) <= 2,
        "the reset is the next hour in India: {resets_at}"
    );
    refused(&gateway, &alice, true, ("user", "hour"), "inference").await;

    // The hour ends: the hourly spending starts again from zero; the weekly spending is
    // unchanged. Her inference call is charged its price per request.
    end_the_hour(&stack);
    assert_eq!(user_spent(&stack, "week"), (2 * CHAT_NANOS).to_string());
    allowed(&gateway, &alice, true, "alice's inference in the new hour").await;
    allowed(&gateway, &alice, false, "alice's third chat").await;
    allowed(&gateway, &alice, false, "alice's fourth chat").await;
    charged(&stack, 5).await;
    assert_eq!(
        user_spent(&stack, "week"),
        (4 * CHAT_NANOS + INFER_NANOS).to_string()
    );
    // Both are used up now; the refusal names the one that resets last, the week, which ends
    // on Monday at midnight in India.
    let (_, resets_at) = refused(&gateway, &alice, false, ("user", "week"), "chat").await;
    assert!(resets_at.ends_with("T00:00:00+05:30"), "{resets_at}");
    // Another hour ends: the weekly budget alone still refuses both kinds of request.
    end_the_hour(&stack);
    assert_eq!(
        user_spent(&stack, "hour"),
        "0",
        "no spending in the new hour"
    );
    refused(&gateway, &alice, false, ("user", "week"), "chat").await;
    refused(&gateway, &alice, true, ("user", "week"), "inference").await;

    // An organization's budget: dave's organization, globex, may spend $0.000005 a day, which
    // one chat uses up; his own hourly budget still has money left. The day ends at midnight in
    // India.
    allowed(&gateway, &dave, false, "dave's first chat").await;
    charged(&stack, 6).await;
    let (wait, resets_at) = refused(
        &gateway,
        &dave,
        false,
        ("organization", "day"),
        "dave's chat",
    )
    .await;
    assert!(resets_at.ends_with("T00:00:00+05:30"), "{resets_at}");
    assert!(
        (now() + wait + ZONE_OFFSET).rem_euclid(86_400) <= 2,
        "the reset is midnight in India: {resets_at}"
    );

    // A team's budget, through an API key, which is charged to its team: batch may spend
    // $0.000005 in each 30-second period. Start just after a period begins, so the charge and
    // the refusal fall in the same period.
    let into_period = (now() - CUSTOM_ANCHOR).rem_euclid(CUSTOM_LENGTH);
    tokio::time::sleep(Duration::from_secs(
        u64::try_from(CUSTOM_LENGTH - into_period + 1).expect("positive"),
    ))
    .await;
    let batch = Credential::Key(&batch_key);
    let burst = Credential::Key(&burst_key);
    allowed(&gateway, &batch, false, "the batch key's chat").await;
    charged(&stack, 7).await;
    let (status, retry_after, body) = send(&gateway, &batch, false).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    let budget = &body["error"]["budget"];
    assert_eq!(budget["owner"], "team", "{body}");
    assert_eq!(budget["period"], "custom", "{body}");
    assert_eq!(budget["period_seconds"], CUSTOM_LENGTH, "{body}");
    let message = body["error"]["message"].as_str().expect("a message");
    assert!(message.contains("per 30 seconds"), "{message}");
    let wait = retry_after.expect("a retry-after header");
    let reset = now() + wait;
    assert!(
        (reset - CUSTOM_ANCHOR).rem_euclid(CUSTOM_LENGTH) <= 2 && wait <= CUSTOM_LENGTH,
        "the reset is the end of the 30-second period: {body}"
    );
    // At the reset, the team may spend again.
    tokio::time::sleep(Duration::from_secs(
        u64::try_from(wait + 1).expect("positive"),
    ))
    .await;
    allowed(
        &gateway,
        &batch,
        false,
        "the batch key once its period reset",
    )
    .await;
    charged(&stack, 8).await;

    // A burst near a limit, across both gateways. The burst team has a daily $0.0001; fifteen
    // chats bring it close, then fifty concurrent requests arrive, half at each gateway.
    for index in 0..15 {
        allowed(&gateway, &burst, false, &format!("burst warm-up {index}")).await;
    }
    charged(&stack, 23).await;
    let requests: Vec<_> = (0..50)
        .map(|index| {
            let gateway = if index % 2 == 0 {
                gateway.clone()
            } else {
                second_gateway.clone()
            };
            let key = burst_key.clone();
            tokio::spawn(async move { send(&gateway, &Credential::Key(&key), false).await.0 })
        })
        .collect();
    let mut allowed_in_burst = 0;
    for request in requests {
        let status = request.await.expect("request task");
        match status {
            StatusCode::OK => allowed_in_burst += 1,
            StatusCode::TOO_MANY_REQUESTS => {}
            other => panic!("a burst request got {other}"),
        }
    }
    charged(&stack, 23 + allowed_in_burst).await;
    // What the burst cost, judged from commit times and audit records:
    //
    // - Postgres records when each charge's transaction committed (the stack's Postgres runs
    //   with `track_commit_timestamp` on for this test). Ordering the burst team's charges by
    //   commit time finds the commit that first brought its spending to the limit.
    // - A server check's audit record holds the time the check arrived, before it read the
    //   budgets. Each read is one statement at read committed, so it sees every transaction
    //   committed before it began. A check that arrived after the crossing commit therefore saw
    //   the budget used up and refused, so no allow may be recorded after it. Both times come
    //   from the same host clock (the containers share the kernel's), and a commit becomes
    //   visible a moment after its time is taken, which 10 ms allows for.
    // - The requests that could still be admitted are those whose last allowed server check was
    //   recorded no later than that commit and whose own charge was not committed before it:
    //   the requests not yet charged when the budget ran out. The overspend is at most their
    //   cost.
    let measured = stack.sql(&format!(
        "WITH burst AS ( \
             SELECT c.request_id, c.cost_nanos, pg_xact_commit_timestamp(c.xmin) AS committed \
             FROM charges c \
             JOIN audit_log g ON g.request_id = c.request_id \
               AND g.point = 'gateway' AND g.allowed \
             WHERE g.team_id = 'burst'), \
         running AS ( \
             SELECT committed, sum(cost_nanos) OVER (ORDER BY committed) AS total FROM burst), \
         crossed AS ( \
             SELECT min(committed) AS at FROM running WHERE total >= {BURST_LIMIT_NANOS}), \
         in_flight AS ( \
             SELECT b.cost_nanos FROM burst b, crossed \
             WHERE b.committed >= crossed.at \
               AND (SELECT max(s.recorded_at) FROM audit_log s \
                    WHERE s.request_id = b.request_id AND s.point = 'server' AND s.allowed) \
                   <= crossed.at) \
         SELECT (SELECT sum(cost_nanos) FROM burst), \
                (SELECT coalesce(sum(cost_nanos), 0) FROM in_flight), \
                (SELECT count(*) FROM in_flight), \
                (SELECT count(*) FROM audit_log s, crossed \
                 WHERE s.point = 'server' AND s.allowed AND s.team_id = 'burst' \
                   AND s.recorded_at > crossed.at + interval '10 milliseconds')"
    ));
    let numbers: Vec<i64> = measured
        .trim()
        .split('|')
        .map(|value| value.parse().expect("a number"))
        .collect();
    let [spent, in_flight_cost, in_flight, late_allows] = numbers[..] else {
        panic!("four numbers: {measured}");
    };
    let overspend = spent - BURST_LIMIT_NANOS;
    eprintln!(
        "burst: {allowed_in_burst} of 50 allowed across two gateways; spent {spent} nano-dollars \
         against a limit of {BURST_LIMIT_NANOS}: overspend {overspend} nano-dollars (${:.6}); \
         {in_flight} requests costing {in_flight_cost} were admitted but not yet charged when \
         the budget ran out",
        overspend as f64 / 1e9,
    );
    assert!(
        overspend > 0,
        "the burst went over the limit, so the bound is tested"
    );
    assert!(
        overspend <= in_flight_cost,
        "the overspend is at most the cost of the requests not yet charged when the budget ran out"
    );
    assert_eq!(late_allows, 0, "allowed after the budget ran out");
    // Further requests are refused, at both gateways.
    for gateway in [&gateway, &second_gateway] {
        let (status, _, body) = send(gateway, &burst, false).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    }

    // Every charge is for a request that the gateway check and a server check allowed, and
    // went to the budgets that server check recorded.
    let unlinked = stack.sql(
        "SELECT count(*) FROM charges c WHERE NOT EXISTS ( \
             SELECT 1 FROM audit_log g WHERE g.request_id = c.request_id \
               AND g.point = 'gateway' AND g.allowed) \
           OR NOT EXISTS ( \
             SELECT 1 FROM audit_log s WHERE s.request_id = c.request_id \
               AND s.point = 'server' AND s.allowed AND s.budget_ids IS NOT NULL)",
    );
    assert_eq!(unlinked.trim(), "0", "every charge links to its checks");

    // The spending metrics: dollars and tokens by user, team, organization, and model. alice's
    // four chats, and the batch key's two (an API key has no user).
    let metrics = stack.compose_ok(&[
        "exec",
        "-T",
        "agentgateway",
        "/probe/busybox",
        "wget",
        "-q",
        "-O",
        "-",
        "http://companion:9100/metrics",
    ]);
    let alice_user = provider.user_id(&alice_token);
    let alice_labels = format!(
        "user=\"{alice_user}\",team=\"ml-platform\",organization=\"acme\",model=\"general-chat\""
    );
    let batch_labels =
        "user=\"\",team=\"batch\",organization=\"\",model=\"general-chat\"".to_owned();
    for (labels, chats) in [(alice_labels, 4), (batch_labels, 2)] {
        let value = |metric: &str| -> f64 {
            let prefix = format!("{metric}{{{labels}}} ");
            metrics
                .lines()
                .find_map(|line| line.strip_prefix(&prefix))
                .unwrap_or_else(|| panic!("{prefix} missing from\n{metrics}"))
                .parse()
                .expect("a number")
        };
        let dollars = value("companion_spend_dollars_total");
        assert!(
            (dollars - chats as f64 * CHAT_NANOS as f64 / 1e9).abs() < 1e-12,
            "{labels}: {dollars}"
        );
        assert_eq!(value("companion_charged_requests_total"), f64::from(chats));
        let input = format!("{labels},kind=\"input\"");
        let output = format!("{labels},kind=\"output\"");
        for (labels, tokens) in [(input, 11), (output, 7)] {
            let prefix = format!("companion_tokens_total{{{labels}}} ");
            let count: f64 = metrics
                .lines()
                .find_map(|line| line.strip_prefix(&prefix))
                .unwrap_or_else(|| panic!("{prefix} missing from\n{metrics}"))
                .parse()
                .expect("a number");
            assert_eq!(count, f64::from(chats * tokens), "{labels}");
        }
    }

    stack.compose_ok(&["down", "--volumes", "--remove-orphans"]);
    for kind in ["ps", "network", "volume"] {
        assert_eq!(stack.leftovers(kind), "", "no {kind} left");
    }
}
