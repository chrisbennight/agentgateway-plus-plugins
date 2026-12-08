//! Reading the gateway's Prometheus metrics.
//!
//! agentgateway serves its metrics in the Prometheus text format on its stats port (see
//! [`crate::gateway::Gateway::stats_url`]). These helpers fetch that text and pick out samples.

use std::collections::BTreeMap;

use crate::Result;
use crate::gateway::Gateway;

/// One sample of a metric: its labels and its value.
#[derive(Clone, Debug, PartialEq)]
pub struct Sample {
    pub labels: BTreeMap<String, String>,
    pub value: f64,
}

/// Fetches the gateway's metrics in the Prometheus text format.
pub async fn scrape(gateway: &Gateway) -> Result<String> {
    let response = gateway
        .client()
        .get(gateway.stats_url("/metrics"))
        .send()
        .await?
        .error_for_status()?;
    Ok(response.text().await?)
}

/// Returns every sample of the metric called exactly `name` in Prometheus text.
pub fn samples(text: &str, name: &str) -> Vec<Sample> {
    text.lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| parse_line(line.trim()))
        .filter(|(sample_name, _)| sample_name == name)
        .map(|(_, sample)| sample)
        .collect()
}

/// Parses `name{label="value",...} number` or `name number`. Returns `None` for anything else.
fn parse_line(line: &str) -> Option<(String, Sample)> {
    let name_end = line.find(['{', ' '])?;
    let name = line[..name_end].to_owned();
    let mut rest = &line[name_end..];
    let mut labels = BTreeMap::new();
    if let Some(after_brace) = rest.strip_prefix('{') {
        let (parsed, remainder) = parse_labels(after_brace)?;
        labels = parsed;
        rest = remainder;
    }
    // A timestamp may follow the value; it is ignored.
    let value = rest.split_whitespace().next()?.parse().ok()?;
    Some((name, Sample { labels, value }))
}

/// Parses labels up to and including the closing brace, returning them and the text after it.
fn parse_labels(mut text: &str) -> Option<(BTreeMap<String, String>, &str)> {
    let mut labels = BTreeMap::new();
    loop {
        text = text.trim_start_matches([',', ' ']);
        if let Some(rest) = text.strip_prefix('}') {
            return Some((labels, rest));
        }
        let (key, after_key) = text.split_once("=\"")?;
        let mut value = String::new();
        let mut chars = after_key.char_indices();
        let end = loop {
            match chars.next()? {
                (index, '"') => break index,
                (_, '\\') => match chars.next()?.1 {
                    'n' => value.push('\n'),
                    other => value.push(other),
                },
                (_, other) => value.push(other),
            }
        };
        labels.insert(key.trim().to_owned(), value);
        text = &after_key[end + 1..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_out_samples_with_their_labels() {
        let text = "# HELP cost Cost.\n# TYPE cost counter\n\
            cost_total{model=\"a\",note=\"say \\\"hi\\\", ok\"} 0.5\n\
            cost_total_other 3\n\
            plain_total 2 1700000000\n";
        let cost = samples(text, "cost_total");
        assert_eq!(cost.len(), 1);
        assert_eq!(cost[0].labels["model"], "a");
        assert_eq!(cost[0].labels["note"], "say \"hi\", ok");
        assert!((cost[0].value - 0.5).abs() < f64::EPSILON);
        let plain = samples(text, "plain_total");
        assert_eq!(plain.len(), 1);
        assert!(plain[0].labels.is_empty());
        assert!(samples(text, "missing").is_empty());
    }
}
