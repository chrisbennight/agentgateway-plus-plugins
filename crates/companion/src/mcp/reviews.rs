//! Review of MCP tool definitions.
//!
//! Every ordinary tool list is compared with what is recorded, and a new or changed definition is
//! recorded as pending. What that means for callers depends on the server's [`ReviewMode`]:
//!
//! | | `off` | `record` (default) | `require` |
//! |---|---|---|---|
//! | New tool | usable | usable | waits for approval |
//! | Wording changed | usable | usable | usable; callers see the approved definition |
//! | Behaviour changed | usable | usable | waits for approval |
//! | Rejected tool | usable | unusable | unusable |
//!
//! [`definitions`] says which change is which. A rejection belongs to the tool: it
//! lasts through later definitions until an admin approves one. Review never permits a tool; the
//! policy decides that.
//!
//! The modes an admin chose are in the database and are read with every decision, so a change of
//! mode applies to the next request at every instance and touches no decision already made.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;

use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio_postgres::error::Severity;
use tokio_postgres::{GenericClient, Row};

use super::Records;
use super::definitions::Comparable;
use crate::Error;
use crate::config::{ReviewMode, ToolReviewSettings};
use crate::metrics::Change;

/// The row of `mcp_review_modes` for every server without a mode of its own.
const EVERY_SERVER: &str = "";

pub struct Definition<'a> {
    server: &'a str,
    tool: &'a str,
    text: String,
    /// Of the whole definition. Instances of the release before review modes compare it too.
    fingerprint: String,
    /// A fingerprint of everything but the name, which depends on the route: the same tool may be
    /// `search` on one and `docs_search` on another.
    content: String,
}

impl<'a> Definition<'a> {
    pub fn new(server: &'a str, tool: &'a str, value: &mut Value) -> Self {
        value.sort_all_objects();
        let text = value.to_string();
        let mut content = Sha256::new();
        for field in value.as_object().into_iter().flatten() {
            if field.0 != "name" {
                content.update(serde_json::to_vec(&field).expect("a JSON value is text"));
            }
        }
        Self {
            server,
            tool,
            fingerprint: hexadecimal(&Sha256::digest(text.as_bytes())),
            content: hexadecimal(&content.finalize()),
            text,
        }
    }
}

/// The definition recorded as `text`, prepared for comparison.
fn comparable(text: &str) -> Result<Comparable, serde_json::Error> {
    Ok(Comparable::new(&serde_json::from_str(text)?))
}

fn hexadecimal(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Why review keeps a tool from callers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Withheld {
    AwaitingReview,
    Rejected,
}

impl Withheld {
    /// As the audit log records it.
    pub fn reason(self) -> &'static str {
        match self {
            Self::AwaitingReview => "awaiting review",
            Self::Rejected => "rejected in review",
        }
    }
}

/// What review says about one listed tool.
#[derive(Clone, Debug, PartialEq)]
pub enum Reviewed {
    /// Callers see the definition as the server listed it.
    AsListed,
    /// Callers see this approved definition while a change to its wording waits for review.
    AsApproved(Value),
    Withheld(Withheld),
    /// Another entry of the list with the same name stands for the tool. A call names only the
    /// tool, so callers lose nothing, and they see no definition that review does not show.
    Repeated,
}

pub trait Reviews: Send + Sync {
    /// Records the new and changed definitions among `tools`, a server's answer to a tool list,
    /// and says what callers see of each.
    fn review(
        &self,
        tools: &[Definition<'_>],
    ) -> impl Future<Output = Result<Vec<Reviewed>, Error>> + Send;

    /// Why review stops a call to `tool`, if it does. A tool never listed has no definition to
    /// review, which stops it only where approval is required.
    fn withheld(
        &self,
        server: &str,
        tool: &str,
    ) -> impl Future<Output = Result<Option<Withheld>, Error>> + Send;
}

/// Where a mode comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModeSource {
    /// Chosen by an admin while the service runs.
    Admin,
    Settings,
    /// Nothing says otherwise.
    Default,
}

impl ModeSource {
    pub fn name(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Settings => "settings",
            Self::Default => "default",
        }
    }
}

/// The review modes in force.
#[derive(Clone, Debug)]
pub struct Modes {
    settings: ToolReviewSettings,
    chosen: BTreeMap<String, ReviewMode>,
}

impl Modes {
    /// The modes now, with those an admin chose for the deployment and, of single servers, for
    /// `servers`, or for all of them.
    pub async fn read(
        client: &impl GenericClient,
        settings: &ToolReviewSettings,
        servers: Option<&[&str]>,
    ) -> Result<Self, Error> {
        let rows = client
            .query(
                "SELECT server, mode FROM mcp_review_modes
                 WHERE $1::text[] IS NULL OR server = $2 OR server = ANY($1::text[])",
                &[&servers, &EVERY_SERVER],
            )
            .await?;
        let chosen = rows
            .iter()
            .map(|row| {
                let mode = ReviewMode::named(row.try_get(1)?).ok_or("an unknown review mode")?;
                Ok((row.try_get(0)?, mode))
            })
            .collect::<Result<_, Error>>()?;
        Ok(Self {
            settings: settings.clone(),
            chosen,
        })
    }

    /// The mode of every server without one of its own.
    pub fn deployment(&self) -> (ReviewMode, ModeSource) {
        match (self.chosen.get(EVERY_SERVER), self.settings.mode) {
            (Some(mode), _) => (*mode, ModeSource::Admin),
            (None, Some(mode)) => (mode, ModeSource::Settings),
            (None, None) => (ReviewMode::default(), ModeSource::Default),
        }
    }

    /// `server`'s own mode, if it has one.
    pub fn own(&self, server: &str) -> Option<(ReviewMode, ModeSource)> {
        self.chosen
            .get(server)
            .filter(|_| server != EVERY_SERVER)
            .map(|mode| (*mode, ModeSource::Admin))
            .or_else(|| {
                self.settings
                    .servers
                    .get(server)
                    .map(|mode| (*mode, ModeSource::Settings))
            })
    }

    /// The mode that applies to `server`.
    pub fn of(&self, server: &str) -> ReviewMode {
        self.own(server).unwrap_or_else(|| self.deployment()).0
    }

    /// The servers with a mode of their own.
    pub fn servers(&self) -> impl Iterator<Item = &str> {
        self.chosen
            .keys()
            .chain(self.settings.servers.keys())
            .map(String::as_str)
            .filter(|server| *server != EVERY_SERVER)
    }
}

/// Sets the mode an admin chose for `server`, or for every server without one of its own, or
/// with no `mode` returns it to the settings file's. The caller holds the transaction and records
/// the change.
pub async fn choose_mode(
    transaction: &tokio_postgres::Transaction<'_>,
    server: Option<&str>,
    mode: Option<ReviewMode>,
) -> Result<(), Error> {
    let server = server.unwrap_or(EVERY_SERVER);
    match mode {
        Some(mode) => {
            transaction
                .execute(
                    "INSERT INTO mcp_review_modes (server, mode) VALUES ($1, $2)
                     ON CONFLICT (server) DO UPDATE SET mode = EXCLUDED.mode",
                    &[&server, &mode.name()],
                )
                .await?
        }
        None => {
            transaction
                .execute("DELETE FROM mcp_review_modes WHERE server = $1", &[&server])
                .await?
        }
    };
    Ok(())
}

/// Where a tool's review stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Standing {
    pub approved: bool,
    /// Rejected, as this definition or an earlier one, and not approved since.
    pub rejected: bool,
    /// Pending, and differing from the approved definition in wording only.
    pub wording_only: bool,
    /// A list showed another behaviour than the recorded one, which is not recorded: the
    /// database refused it, or the list holds several definitions of one name.
    pub change_not_recorded: bool,
}

impl Standing {
    /// The columns [`Standing::from_row`] reads, of `mcp_tool_reviews`: with the definitions of a
    /// row nobody has compared yet, as an instance of an earlier release leaves it.
    pub const COLUMNS: &str = "state, rejected_before,
         wording_only AND compared IS NOT DISTINCT FROM fingerprint,
         CASE WHEN state = 'pending' AND compared IS DISTINCT FROM fingerprint
             THEN definition END,
         CASE WHEN state = 'pending' AND compared IS DISTINCT FROM fingerprint
             THEN last_approved END,
         change_not_recorded";

    /// How many columns that is.
    pub const WIDTH: usize = 6;

    /// Reads [`Standing::COLUMNS`] starting at column `first`; `None` where they are null
    /// because nothing is recorded.
    pub fn from_row(row: &Row, first: usize) -> Result<Option<Self>, Error> {
        let Some(state) = row.try_get::<_, Option<&str>>(first)? else {
            return Ok(None);
        };
        let wording_only = match (
            row.try_get::<_, Option<&str>>(first + 3)?,
            row.try_get::<_, Option<&str>>(first + 4)?,
        ) {
            (Some(definition), Some(approved)) => {
                comparable(approved)?.same_behaviour(&comparable(definition)?)
            }
            _ => row.try_get(first + 2)?,
        };
        Ok(Some(Self {
            approved: state == "approved",
            rejected: state == "rejected"
                || (state == "pending" && row.try_get::<_, bool>(first + 1)?),
            wording_only: state == "pending" && wording_only,
            change_not_recorded: row.try_get(first + 5)?,
        }))
    }

    /// Why review keeps a tool from callers in `mode`, given its standing if it is recorded.
    pub fn withheld(standing: Option<Self>, mode: ReviewMode) -> Option<Withheld> {
        match mode {
            ReviewMode::Off => None,
            _ if standing.is_some_and(|standing| standing.rejected) => Some(Withheld::Rejected),
            ReviewMode::Record => None,
            ReviewMode::Require => standing
                .is_none_or(|standing| {
                    standing.change_not_recorded || !(standing.approved || standing.wording_only)
                })
                .then_some(Withheld::AwaitingReview),
        }
    }
}

/// A tool as recorded.
struct Recorded {
    /// [`Definition::content`] of the recorded definition, unless an instance of an earlier
    /// release recorded it: then the comparison with the approved definition is still to be made.
    content: Option<String>,
    standing: Standing,
    /// The approved definition, where callers may see it instead of the current one.
    approved: Option<String>,
}

type Key<'a> = (&'a str, &'a str);

impl Records {
    /// What is recorded about `keys`, with the approved definitions of the servers in `requiring`,
    /// which require approval: callers of the others never see those.
    async fn recorded<'a>(
        client: &impl GenericClient,
        keys: &[Key<'a>],
        requiring: &[&str],
    ) -> Result<HashMap<Key<'a>, Recorded>, Error> {
        let (servers, tools): (Vec<&str>, Vec<&str>) = keys.iter().copied().unzip();
        let rows = client
            .query(
                &format!(
                    "SELECT asked.position,
                         CASE WHEN compared = fingerprint AND NOT change_not_recorded
                             THEN content END, {},
                         CASE WHEN state = 'pending' AND wording_only AND server = ANY($3)
                             THEN last_approved END
                     FROM unnest($1::text[], $2::text[])
                         WITH ORDINALITY AS asked(server, tool, position)
                     JOIN mcp_tool_reviews USING (server, tool)",
                    Standing::COLUMNS
                ),
                &[&servers, &tools, &requiring],
            )
            .await?;
        rows.iter()
            .map(|row| {
                let position = usize::try_from(row.try_get::<_, i64>(0)?)?;
                let key = position
                    .checked_sub(1)
                    .and_then(|index| keys.get(index))
                    .ok_or("a review for a tool not asked about")?;
                Ok((
                    *key,
                    Recorded {
                        content: row.try_get(1)?,
                        standing: Standing::from_row(row, 2)?.ok_or("a review without a state")?,
                        approved: row.try_get(2 + Standing::WIDTH)?,
                    },
                ))
            })
            .collect()
    }

    /// Records `changed`, each tool with the definitions listed for it, and returns where each
    /// tool then stands, in the same order. `client` stays the caller's for the next statement,
    /// unless the error may have broken it: then the next statement takes another.
    async fn record(
        &self,
        client: &mut Option<deadpool_postgres::Object>,
        changed: &[(Key<'_>, Vec<&Definition<'_>>)],
    ) -> Result<Vec<Recorded>, Error> {
        let recorded = self.record_on(self.connected(client).await?, changed).await;
        // The pool notices a broken connection only a moment later. Until then it would hand the
        // same one out again.
        if recorded.as_ref().is_err_and(may_break_the_connection)
            && let Some(broken) = client.take()
        {
            drop(deadpool_postgres::Object::take(broken));
        }
        recorded
    }

    /// The connection `client` holds, or a new one that it holds from then on.
    async fn connected<'c>(
        &self,
        client: &'c mut Option<deadpool_postgres::Object>,
    ) -> Result<&'c mut deadpool_postgres::Object, Error> {
        if client.is_none() {
            *client = Some(self.pool.get().await?);
        }
        client.as_mut().ok_or_else(|| "no connection".into())
    }

    /// Records `changed` in one transaction. Two lists at once take turns on the tools both
    /// change.
    async fn record_on(
        &self,
        client: &mut deadpool_postgres::Object,
        changed: &[(Key<'_>, Vec<&Definition<'_>>)],
    ) -> Result<Vec<Recorded>, Error> {
        let positions: HashMap<Key<'_>, usize> = changed
            .iter()
            .enumerate()
            .map(|(position, (key, _))| (*key, position))
            .collect();
        let newest = || changed.iter().filter_map(|(_, listed)| listed.last());
        let servers: Vec<&str> = newest().map(|definition| definition.server).collect();
        let tools: Vec<&str> = newest().map(|definition| definition.tool).collect();
        let fingerprints: Vec<&str> = newest().map(|d| d.fingerprint.as_str()).collect();
        let texts: Vec<&str> = newest().map(|d| d.text.as_str()).collect();
        let transaction = client.transaction().await?;
        // Adds the tools never seen, and locks and returns the others as they are. A row this
        // statement added has no `xmax`, the mark of a transaction that locked or replaced it.
        let rows = transaction
            .query(
                "INSERT INTO mcp_tool_reviews AS current (server, tool, fingerprint, definition)
                 SELECT * FROM unnest($1::text[], $2::text[], $3::text[], $4::text[])
                     AS listed(server, tool, fingerprint, definition)
                 ORDER BY listed.server, listed.tool
                 ON CONFLICT (server, tool) DO UPDATE SET server = current.server
                 RETURNING server, tool, xmax = 0, state, rejected_before, last_approved,
                     definition",
                &[&servers, &tools, &fingerprints, &texts],
            )
            .await?;
        let mut found: Vec<Option<Recorded>> = changed.iter().map(|_| None).collect();
        let (mut same, mut different) = (Updates::default(), Updates::default());
        let mut to_review = Vec::new();
        for row in &rows {
            let position = *positions
                .get(&(row.try_get(0)?, row.try_get(1)?))
                .ok_or("a review for a tool not listed")?;
            let added: bool = row.try_get(2)?;
            let state: &str = row.try_get(3)?;
            let rejected = state == "rejected" || (state == "pending" && row.try_get(4)?);
            let approved: Option<String> = row.try_get(5)?;
            let last_approved = approved.as_deref().map(comparable).transpose()?;
            // A list may repeat a name. The definition to review is then the one furthest from
            // what is approved, and the last of those equally far.
            let mut current = None;
            let mut listed = Vec::with_capacity(changed[position].1.len());
            for definition in &changed[position].1 {
                listed.push((*definition, comparable(&definition.text)?));
            }
            for (definition, value) in &listed {
                let is = |same: fn(&Comparable, &Comparable) -> bool| {
                    last_approved.as_ref().is_some_and(|a| same(a, value))
                };
                let distance = (
                    !is(Comparable::same_behaviour),
                    !is(Comparable::same_for_review),
                );
                if current
                    .as_ref()
                    .is_none_or(|(furthest, _, _)| distance >= *furthest)
                {
                    current = Some((distance, *definition, value));
                }
            }
            let ((new_behaviour, new_text), definition, value) =
                current.ok_or("a tool without a definition")?;
            // The review shows one of them, so an approval says nothing about another behaviour.
            let change_not_recorded = listed.iter().any(|(_, other)| !other.same_behaviour(value));
            let earlier = comparable(row.try_get(6)?)?;
            let unchanged = earlier.same_for_review(value);
            let state = match state {
                "approved" if unchanged => "approved",
                "rejected" if unchanged => "rejected",
                // What an admin approved needs no second approval when a server returns to it.
                _ if !new_text && !rejected => "approved",
                _ => "pending",
            };
            let wording_only = !new_behaviour;
            let change = if added {
                Some(Change::New)
            } else if unchanged {
                None
            } else if earlier.same_behaviour(value) {
                Some(Change::Wording)
            } else {
                Some(Change::Behaviour)
            };
            if let (Some(change), "pending") = (change, state) {
                to_review.push((definition.server, change));
            }
            let updates = if unchanged { &mut same } else { &mut different };
            updates.push(definition, state, wording_only, change_not_recorded);
            let standing = Standing {
                approved: state == "approved",
                rejected,
                wording_only: state == "pending" && wording_only,
                change_not_recorded,
            };
            found[position] = Some(Recorded {
                content: Some(definition.content.clone()),
                standing,
                approved: approved.filter(|_| standing.wording_only),
            });
        }
        same.apply(&transaction, "").await?;
        // Another definition is another review: a decision about the earlier one does not fit it.
        different
            .apply(&transaction, "id = DEFAULT, first_seen_at = DEFAULT,")
            .await?;
        transaction.commit().await?;
        for (server, change) in to_review {
            self.metrics.count_tool_change(server, change);
        }
        found
            .into_iter()
            .map(|recorded| recorded.ok_or_else(|| "a listed tool was not recorded".into()))
            .collect()
    }

    /// Marks the tools among `changed`, which could not be recorded, that differ from what is
    /// recorded in more than wording: no approval of that, earlier or later, fits them. Adds to
    /// `now` what is recorded of each tool, with its mark, also when the marks cannot be written.
    /// The mark holds none of what the database may have refused, and every instance sees it.
    async fn mark_not_recorded<'a>(
        &self,
        client: &mut Option<deadpool_postgres::Object>,
        changed: &[&(Key<'a>, Vec<&Definition<'_>>)],
        now: &mut HashMap<Key<'a>, Recorded>,
    ) -> Result<(), Error> {
        let (servers, tools): (Vec<&str>, Vec<&str>) = changed.iter().map(|(key, _)| *key).unzip();
        let client = self.connected(client).await?;
        let rows = client
            .query(
                &format!(
                    "SELECT asked.position, id, definition, last_approved,
                         CASE WHEN compared = fingerprint THEN content END, {}
                     FROM unnest($1::text[], $2::text[])
                         WITH ORDINALITY AS asked(server, tool, position)
                     JOIN mcp_tool_reviews USING (server, tool)",
                    Standing::COLUMNS
                ),
                &[&servers, &tools],
            )
            .await?;
        let mut ids = Vec::new();
        for row in &rows {
            let position = usize::try_from(row.try_get::<_, i64>(0)?)?;
            let (key, listed) = position
                .checked_sub(1)
                .and_then(|index| changed.get(index))
                .ok_or("a review for a tool not asked about")?;
            // Definitions that cannot be compared may differ in anything.
            let same_behaviour = comparable(row.try_get(2)?).is_ok_and(|recorded| {
                listed.iter().all(|definition| {
                    comparable(&definition.text).is_ok_and(|value| recorded.same_behaviour(&value))
                })
            });
            // A standing that cannot be read must not keep the others from being marked.
            let standing = Standing::from_row(row, 5).ok().flatten();
            if !same_behaviour || standing.is_none() {
                ids.push(row.try_get::<_, i64>(1)?);
            }
            if let Some(mut standing) = standing {
                standing.change_not_recorded |= !same_behaviour;
                let recorded = Recorded {
                    content: row.try_get(4)?,
                    standing,
                    approved: row.try_get(3)?,
                };
                now.insert(*key, recorded);
            }
        }
        if ids.is_empty() {
            return Ok(());
        }
        // The id changes with the definition, so one recorded meanwhile gets no mark. Rows are
        // locked in the order every change of several locks them.
        client
            .execute(
                "UPDATE mcp_tool_reviews SET change_not_recorded = true WHERE id IN (
                     SELECT id FROM mcp_tool_reviews WHERE id = ANY($1)
                     ORDER BY server, tool FOR UPDATE)",
                &[&ids],
            )
            .await?;
        Ok(())
    }
}

/// Changes to rows of `mcp_tool_reviews`, one array for each column.
#[derive(Default)]
struct Updates<'a> {
    servers: Vec<&'a str>,
    tools: Vec<&'a str>,
    fingerprints: Vec<&'a str>,
    contents: Vec<&'a str>,
    texts: Vec<&'a str>,
    states: Vec<&'static str>,
    wording_only: Vec<bool>,
    changes_not_recorded: Vec<bool>,
}

impl<'a> Updates<'a> {
    fn push(
        &mut self,
        definition: &'a Definition<'_>,
        state: &'static str,
        wording_only: bool,
        change_not_recorded: bool,
    ) {
        self.servers.push(definition.server);
        self.tools.push(definition.tool);
        self.fingerprints.push(&definition.fingerprint);
        self.texts.push(&definition.text);
        self.states.push(state);
        self.wording_only.push(wording_only);
        self.changes_not_recorded.push(change_not_recorded);
        self.contents.push(&definition.content);
    }

    /// Makes the changes, with `also` set as well: a fixed piece of SQL. The database itself keeps
    /// `rejected_before` when the state changes.
    async fn apply(
        &self,
        transaction: &tokio_postgres::Transaction<'_>,
        also: &'static str,
    ) -> Result<(), Error> {
        if self.servers.is_empty() {
            return Ok(());
        }
        transaction
            .execute(
                &format!(
                    "UPDATE mcp_tool_reviews AS review
                     SET {also} fingerprint = new.fingerprint, definition = new.definition,
                         state = new.state, compared = new.fingerprint,
                         wording_only = new.wording_only, content = new.content,
                         change_not_recorded = new.change_not_recorded
                     FROM unnest($1::text[], $2::text[], $3::text[], $4::text[], $5::text[],
                                 $6::boolean[], $7::text[], $8::boolean[])
                         AS new(server, tool, fingerprint, definition, state, wording_only,
                                content, change_not_recorded)
                     WHERE review.server = new.server AND review.tool = new.tool"
                ),
                &[
                    &self.servers,
                    &self.tools,
                    &self.fingerprints,
                    &self.texts,
                    &self.states,
                    &self.wording_only,
                    &self.contents,
                    &self.changes_not_recorded,
                ],
            )
            .await?;
        Ok(())
    }
}

/// Whether the database, or this service reading what it returned, objects to the definitions
/// themselves. Any other failure, such as a full disk or a database that accepts no changes, would
/// meet each of them alike.
fn concerns_the_data(error: &Error) -> bool {
    match error.downcast_ref::<tokio_postgres::Error>() {
        // Data exceptions, broken constraints, and values over a limit of the database.
        Some(error) => error.code().is_some_and(|code| {
            ["22", "23", "54"]
                .iter()
                .any(|class| code.code().starts_with(class))
        }),
        None => error.is::<serde_json::Error>(),
    }
}

/// Whether the connection may be unusable after `error`. It is not when the database reported the
/// error of one statement only.
fn may_break_the_connection(error: &Error) -> bool {
    error
        .downcast_ref::<tokio_postgres::Error>()
        .is_some_and(|error| {
            error
                .as_db_error()
                .is_none_or(|error| error.parsed_severity() != Some(Severity::Error))
        })
}

impl Reviews for Records {
    async fn review(&self, tools: &[Definition<'_>]) -> Result<Vec<Reviewed>, Error> {
        let servers: BTreeSet<&str> = tools.iter().map(|definition| definition.server).collect();
        let servers: Vec<&str> = servers.into_iter().collect();
        let client = self.pool.get().await?;
        let modes = Modes::read(&**client, &self.reviews, Some(&servers)).await?;
        let modes: HashMap<&str, ReviewMode> = servers
            .iter()
            .map(|server| (*server, modes.of(server)))
            .collect();
        let mut listed: BTreeMap<Key<'_>, Vec<&Definition<'_>>> = BTreeMap::new();
        for definition in tools {
            if modes[definition.server] != ReviewMode::Off {
                listed
                    .entry((definition.server, definition.tool))
                    .or_default()
                    .push(definition);
            }
        }
        if listed.is_empty() {
            return Ok(vec![Reviewed::AsListed; tools.len()]);
        }
        let keys: Vec<Key<'_>> = listed.keys().copied().collect();
        let requiring: Vec<&str> = servers
            .iter()
            .copied()
            .filter(|server| modes[server] == ReviewMode::Require)
            .collect();
        let mut recorded = Self::recorded(&**client, &keys, &requiring).await?;
        // Recording uses the same connection, so it does not fail because none is free by then.
        let mut client = Some(client);
        // One name with several definitions is one tool: a call names only the tool. Callers see the
        // definition that review shows or, if none could be recorded, the last one listed.
        let repeated: Vec<Key<'_>> = listed
            .iter()
            .filter(|(_, definitions)| {
                definitions
                    .iter()
                    .any(|definition| definition.content != definitions[0].content)
            })
            .map(|(key, _)| *key)
            .collect();
        if let Some((server, tool)) = repeated.first() {
            tracing::warn!(
                server,
                tool,
                more = repeated.len() - 1,
                "an MCP server lists a tool more than once with different definitions; callers \
                 see one of them at most"
            );
        }
        let last_listed: HashMap<Key<'_>, &str> = listed
            .iter()
            .filter_map(|(key, listed)| Some((*key, listed.last()?.content.as_str())))
            .collect();
        let changed: Vec<_> = listed
            .into_iter()
            .filter(|(key, definitions)| {
                recorded.get(key).is_none_or(|recorded| {
                    definitions
                        .iter()
                        .any(|definition| recorded.content.as_ref() != Some(&definition.content))
                })
            })
            .collect();
        let mut to_record = vec![&changed[..]];
        let mut failed: Vec<&(Key<'_>, Vec<&Definition<'_>>)> = Vec::new();
        while let Some(part) = to_record.pop().filter(|part| !part.is_empty()) {
            match self.record(&mut client, part).await {
                Ok(now) => recorded.extend(part.iter().map(|(key, _)| *key).zip(now)),
                // One definition that cannot be recorded keeps no other from review: each half
                // is tried on its own, down to that one.
                Err(error) if part.len() > 1 && concerns_the_data(&error) => {
                    if part.len() == changed.len() {
                        tracing::warn!(
                            error = %crate::db::describe_any(&error),
                            tools = part.len(),
                            "could not record the MCP tool definitions of a list together; \
                             recording them in smaller parts"
                        );
                    }
                    let (first, second) = part.split_at(part.len() / 2);
                    to_record.extend([second, first]);
                }
                Err(error) => {
                    tracing::warn!(
                        error = %crate::db::describe_any(&error),
                        tools = part.len(),
                        server = part[0].0.0,
                        tool = part[0].0.1,
                        "could not record MCP tool definitions for review; the next tool list \
                         tries again"
                    );
                    failed.extend(part);
                }
            }
        }
        // Failing to record a definition is no reason to refuse the list: nobody has rejected the
        // tool. Where approval is required, a change of wording shows callers the approved
        // definition, as when it is recorded, and any other keeps the tool from them until a list
        // is recorded. The mark is set where no approval is required too, as that may change
        // before the next list. When the database is down, the audit record of the list fails
        // too, and that refuses it.
        if !failed.is_empty() {
            let mut now = HashMap::new();
            if let Err(error) = self.mark_not_recorded(&mut client, &failed, &mut now).await {
                tracing::warn!(
                    error = %crate::db::describe_any(&error),
                    tools = failed.len(),
                    server = failed[0].0.0,
                    tool = failed[0].0.1,
                    "could not mark MCP tools whose changes are not recorded; where approval is \
                     required, those approved before can be called until the next tool list"
                );
            }
            for (key, _) in failed {
                if let Some(recorded) = recorded.get_mut(key) {
                    recorded.standing.change_not_recorded = true;
                }
            }
            // This includes tools that another list recorded first in the meantime.
            recorded.extend(now);
        }
        drop(client);
        // The approved definition is handed out once for each name: a repeat of the name would be
        // an exact copy, and a list of many short repeats would take a great deal of memory.
        let mut handed_out = BTreeSet::new();
        let mut shown = last_listed;
        for definition in tools {
            let key = (definition.server, definition.tool);
            if recorded
                .get(&key)
                .is_some_and(|recorded| recorded.content.as_ref() == Some(&definition.content))
            {
                shown.insert(key, &definition.content);
            }
        }
        tools
            .iter()
            .map(|definition| {
                let mode = modes[definition.server];
                let key = (definition.server, definition.tool);
                let recorded = recorded.get(&key);
                let standing = recorded.map(|recorded| recorded.standing);
                if let Some(withheld) = Standing::withheld(standing, mode) {
                    return Ok(Reviewed::Withheld(withheld));
                }
                Ok(
                    match recorded.and_then(|recorded| recorded.approved.as_ref()) {
                        Some(_) if mode == ReviewMode::Require && !handed_out.insert(key) => {
                            Reviewed::Repeated
                        }
                        Some(approved) if mode == ReviewMode::Require => {
                            Reviewed::AsApproved(serde_json::from_str(approved)?)
                        }
                        // There is none for a server whose definitions are not reviewed.
                        _ if shown
                            .get(&key)
                            .is_some_and(|shown| *shown != definition.content) =>
                        {
                            Reviewed::Repeated
                        }
                        _ => Reviewed::AsListed,
                    },
                )
            })
            .collect()
    }

    async fn withheld(&self, server: &str, tool: &str) -> Result<Option<Withheld>, Error> {
        let client = self.pool.get().await?;
        let modes = Modes::read(&**client, &self.reviews, Some(&[server])).await?;
        let mode = modes.of(server);
        if mode == ReviewMode::Off {
            return Ok(None);
        }
        let row = client
            .query_opt(
                &format!(
                    "SELECT {} FROM mcp_tool_reviews WHERE server = $1 AND tool = $2",
                    Standing::COLUMNS
                ),
                &[&server, &tool],
            )
            .await?;
        let standing = match &row {
            Some(row) => Standing::from_row(row, 0)?,
            None => None,
        };
        Ok(Standing::withheld(standing, mode))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_fingerprint_covers_every_field_and_ignores_key_order() {
        let mut value = json!({"name":"read", "extra":{"a":1,"b":2}});
        let first = Definition::new("docs", "read", &mut value).fingerprint;
        let mut reordered = json!({"extra":{"b":2,"a":1},"name":"read"});
        assert_eq!(
            first,
            Definition::new("docs", "read", &mut reordered).fingerprint
        );
        let mut changed = value.clone();
        changed["extra"] = json!({"a":1});
        assert_ne!(
            first,
            Definition::new("docs", "read", &mut changed).fingerprint
        );
    }

    #[test]
    fn the_name_a_route_lists_a_tool_under_does_not_change_its_content() {
        let content = |mut value: Value| Definition::new("docs", "read", &mut value).content;
        let listed = |name: &str, text: &str| json!({"name": name, "description": text});
        let plain = content(listed("read", "Reads"));
        assert_eq!(plain, content(listed("docs_read", "Reads")));
        assert_ne!(plain, content(listed("read", "Writes")));
    }

    #[test]
    fn a_servers_own_mode_comes_first_and_an_admins_choice_before_the_settings() {
        let settings = |text: &str| toml::from_str::<ToolReviewSettings>(text).expect("settings");
        let modes = |text: &str, chosen: &[(&str, ReviewMode)]| Modes {
            settings: settings(text),
            chosen: chosen
                .iter()
                .map(|(server, mode)| ((*server).to_owned(), *mode))
                .collect(),
        };
        use ReviewMode::{Off, Record, Require};
        let nothing = modes("", &[]);
        assert_eq!(nothing.deployment(), (Record, ModeSource::Default));
        assert_eq!(nothing.of("docs"), Record);
        let file = "mode = \"require\"\nservers.docs = \"off\"";
        let from_file = modes(file, &[]);
        assert_eq!(from_file.deployment(), (Require, ModeSource::Settings));
        assert_eq!(from_file.of("docs"), Off);
        assert_eq!(from_file.of("tickets"), Require);
        let chosen = modes(file, &[("", Record)]);
        assert_eq!(chosen.of("tickets"), Record);
        assert_eq!(chosen.of("docs"), Off, "a server's own mode still applies");
        let chosen = modes(file, &[("docs", Require)]);
        assert_eq!(chosen.own("docs"), Some((Require, ModeSource::Admin)));
        assert_eq!(chosen.own("tickets"), None);
        assert_eq!(chosen.servers().collect::<BTreeSet<_>>(), ["docs"].into());
    }

    #[test]
    fn each_mode_withholds_only_what_it_says() {
        use ReviewMode::{Off, Record, Require};
        let standing = |approved, rejected, wording_only| {
            Some(Standing {
                approved,
                rejected,
                wording_only,
                change_not_recorded: false,
            })
        };
        let (waiting, refused) = (Some(Withheld::AwaitingReview), Some(Withheld::Rejected));
        for (standing, record, require) in [
            (None, None, waiting),
            (standing(false, false, false), None, waiting),
            (standing(false, false, true), None, None),
            (standing(true, false, false), None, None),
            (standing(false, true, false), refused, refused),
            (standing(false, true, true), refused, refused),
            (
                standing(true, false, false).map(|standing| Standing {
                    change_not_recorded: true,
                    ..standing
                }),
                None,
                waiting,
            ),
        ] {
            assert_eq!(Standing::withheld(standing, Off), None);
            assert_eq!(Standing::withheld(standing, Record), record);
            assert_eq!(Standing::withheld(standing, Require), require);
        }
    }
}
