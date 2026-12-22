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
}

impl<'a> Definition<'a> {
    pub fn new(server: &'a str, tool: &'a str, value: &mut Value) -> Self {
        value.sort_all_objects();
        let text = value.to_string();
        let fingerprint = Sha256::digest(text.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Self {
            server,
            tool,
            text,
            fingerprint,
        }
    }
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

impl Reviews for Records {
    async fn observe(&self, tools: &[Definition<'_>]) -> Result<(), Error> {
        let servers: Vec<_> = tools.iter().map(|t| t.server).collect();
        let names: Vec<_> = tools.iter().map(|t| t.tool).collect();
        let fingerprints: Vec<_> = tools.iter().map(|t| t.fingerprint.as_str()).collect();
        let texts: Vec<_> = tools.iter().map(|t| t.text.as_str()).collect();
        // When a list repeats a tool name, pick a changed definition for review even if the last entry matches the approved one.
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO mcp_tool_reviews AS current (server, tool, fingerprint, definition)
                 SELECT DISTINCT ON (t.server, t.tool) t.server, t.tool, t.fingerprint, t.definition
                 FROM unnest($1::text[], $2::text[], $3::text[], $4::text[])
                     WITH ORDINALITY AS t(server, tool, fingerprint, definition, position)
                 LEFT JOIN mcp_tool_reviews AS previous USING (server, tool)
                 ORDER BY t.server, t.tool,
                     (t.definition IS DISTINCT FROM previous.last_approved) DESC, t.position DESC
                 ON CONFLICT (server, tool) DO UPDATE
                 SET id = DEFAULT, first_seen_at = DEFAULT, fingerprint = EXCLUDED.fingerprint,
                     definition = EXCLUDED.definition, state = 'pending'
                 WHERE current.fingerprint <> EXCLUDED.fingerprint",
                &[&servers, &names, &fingerprints, &texts],
            )
            .await?;
        Ok(())
    }

    async fn visible(&self, tools: &[Definition<'_>]) -> Result<Vec<bool>, Error> {
        let servers: Vec<_> = tools.iter().map(|t| t.server).collect();
        let names: Vec<_> = tools.iter().map(|t| t.tool).collect();
        let fingerprints: Vec<_> = tools.iter().map(|t| t.fingerprint.as_str()).collect();
        let rows = self
            .pool
            .get()
            .await?
            .query(
                "SELECT EXISTS (
                     SELECT 1 FROM mcp_tool_reviews AS r
                     WHERE r.server = t.server AND r.tool = t.tool
                       AND r.state = 'approved' AND r.fingerprint = t.fingerprint
                 )
                 FROM unnest($1::text[], $2::text[], $3::text[])
                     WITH ORDINALITY AS t(server, tool, fingerprint, position)
                 ORDER BY position",
                &[&servers, &names, &fingerprints],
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
