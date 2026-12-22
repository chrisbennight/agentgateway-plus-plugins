use std::future::Future;

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::Records;
use crate::Error;

pub struct Definition<'a> {
    server: &'a str,
    tool: &'a str,
    text: String,
    fingerprint: String,
    /// The fingerprint of the same definition under the name another route gives the tool.
    renamed_fingerprint: String,
}

impl<'a> Definition<'a> {
    pub fn new(server: &'a str, tool: &'a str, value: &mut Value) -> Self {
        value.sort_all_objects();
        let text = value.to_string();
        // A route with several servers puts the server's name before the tool's, and a route with
        // one server does not. Both list the same tool, so a review of either stands for both.
        let prefixed = format!("{server}_{tool}");
        let other = if value["name"] == prefixed.as_str() {
            tool.to_owned()
        } else {
            prefixed
        };
        let listed = std::mem::replace(&mut value["name"], Value::String(other));
        let renamed_fingerprint = fingerprint(&value.to_string());
        value["name"] = listed;
        let fingerprint = fingerprint(&text);
        Self {
            server,
            tool,
            text,
            fingerprint,
            renamed_fingerprint,
        }
    }
}

fn fingerprint(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub trait Reviews: Send + Sync {
    fn observe(&self, tools: &[Definition<'_>]) -> impl Future<Output = Result<(), Error>> + Send;
    fn visible(
        &self,
        tools: &[Definition<'_>],
    ) -> impl Future<Output = Result<Vec<bool>, Error>> + Send;
    fn approved(
        &self,
        server: &str,
        tool: &str,
    ) -> impl Future<Output = Result<bool, Error>> + Send;
    /// The approved tools of `servers` as `(server, tool)`, at most `limit`.
    fn known(
        &self,
        servers: &[String],
        limit: usize,
    ) -> impl Future<Output = Result<Vec<(String, String)>, Error>> + Send;
}

fn renamed_fingerprints<'a>(tools: &'a [Definition<'_>]) -> Vec<&'a str> {
    tools
        .iter()
        .map(|tool| tool.renamed_fingerprint.as_str())
        .collect()
}

impl Reviews for Records {
    async fn observe(&self, tools: &[Definition<'_>]) -> Result<(), Error> {
        let servers: Vec<_> = tools.iter().map(|t| t.server).collect();
        let names: Vec<_> = tools.iter().map(|t| t.tool).collect();
        let fingerprints: Vec<_> = tools.iter().map(|t| t.fingerprint.as_str()).collect();
        let renamed = renamed_fingerprints(tools);
        let texts: Vec<_> = tools.iter().map(|t| t.text.as_str()).collect();
        // When a list repeats a tool name, pick a changed definition for review even if the last entry matches the approved one.
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO mcp_tool_reviews AS current (server, tool, fingerprint, definition)
                 SELECT server, tool, fingerprint, definition FROM (
                     SELECT DISTINCT ON (t.server, t.tool) t.server, t.tool, t.fingerprint,
                         t.definition, t.renamed, previous.fingerprint AS recorded
                     FROM unnest($1::text[], $2::text[], $3::text[], $4::text[], $5::text[])
                         WITH ORDINALITY AS t(server, tool, fingerprint, definition, renamed, position)
                     LEFT JOIN mcp_tool_reviews AS previous USING (server, tool)
                     CROSS JOIN LATERAL (
                         SELECT encode(sha256(convert_to(previous.last_approved, 'UTF8')), 'hex')
                     ) AS approved(fingerprint)
                     ORDER BY t.server, t.tool,
                         (approved.fingerprint IS DISTINCT FROM t.fingerprint
                             AND approved.fingerprint IS DISTINCT FROM t.renamed) DESC,
                         t.position DESC
                 ) AS chosen
                 WHERE recorded IS DISTINCT FROM renamed
                 ON CONFLICT (server, tool) DO UPDATE
                 SET id = DEFAULT, first_seen_at = DEFAULT, fingerprint = EXCLUDED.fingerprint,
                     definition = EXCLUDED.definition, state = 'pending'
                 WHERE current.fingerprint <> EXCLUDED.fingerprint",
                &[&servers, &names, &fingerprints, &texts, &renamed],
            )
            .await?;
        Ok(())
    }

    async fn visible(&self, tools: &[Definition<'_>]) -> Result<Vec<bool>, Error> {
        let servers: Vec<_> = tools.iter().map(|t| t.server).collect();
        let names: Vec<_> = tools.iter().map(|t| t.tool).collect();
        let fingerprints: Vec<_> = tools.iter().map(|t| t.fingerprint.as_str()).collect();
        let renamed = renamed_fingerprints(tools);
        let rows = self
            .pool
            .get()
            .await?
            .query(
                "SELECT EXISTS (
                     SELECT 1 FROM mcp_tool_reviews AS r
                     WHERE r.server = t.server AND r.tool = t.tool
                       AND r.state = 'approved' AND r.fingerprint IN (t.fingerprint, t.renamed)
                 )
                 FROM unnest($1::text[], $2::text[], $3::text[], $4::text[])
                     WITH ORDINALITY AS t(server, tool, fingerprint, renamed, position)
                 ORDER BY position",
                &[&servers, &names, &fingerprints, &renamed],
            )
            .await?;
        rows.iter().map(|row| Ok(row.try_get(0)?)).collect()
    }

    async fn approved(&self, server: &str, tool: &str) -> Result<bool, Error> {
        Ok(self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM mcp_tool_reviews
                 WHERE server = $1 AND tool = $2 AND state = 'approved')",
                &[&server, &tool],
            )
            .await?
            .try_get(0)?)
    }

    async fn known(
        &self,
        servers: &[String],
        limit: usize,
    ) -> Result<Vec<(String, String)>, Error> {
        let rows = self
            .pool
            .get()
            .await?
            .query(
                "SELECT server, tool FROM mcp_tool_reviews
                 WHERE server = ANY($1) AND state = 'approved'
                 ORDER BY server, tool LIMIT $2",
                &[&servers, &i64::try_from(limit)?],
            )
            .await?;
        rows.iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn fingerprints_include_every_field_and_ignore_object_key_order() {
        let mut value = json!({"name":"read", "extra":{"a":1,"b":2}});
        let first = Definition::new("docs", "read", &mut value).fingerprint;
        let mut reordered = json!({"extra":{"b":2,"a":1},"name":"read"});
        assert_eq!(
            first,
            Definition::new("docs", "read", &mut reordered).fingerprint
        );
        // The same tool on a route with several servers, whose names get a prefix.
        let mut prefixed = value.clone();
        prefixed["name"] = json!("docs_read");
        let on_other_route = Definition::new("docs", "read", &mut prefixed);
        assert_ne!(first, on_other_route.fingerprint);
        assert_eq!(first, on_other_route.renamed_fingerprint);
        assert_eq!(
            on_other_route.fingerprint,
            Definition::new("docs", "read", &mut value).renamed_fingerprint
        );
        assert_eq!(prefixed["name"], "docs_read");
        assert_eq!(value["name"], "read");
        for field in [
            "description",
            "inputSchema",
            "outputSchema",
            "annotations",
            "extra",
        ] {
            let mut changed = value.clone();
            changed[field] = json!({"title":"new"});
            assert_ne!(
                first,
                Definition::new("docs", "read", &mut changed).fingerprint,
                "{field}"
            );
        }
    }
}
