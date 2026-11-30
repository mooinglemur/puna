//! The journal viewer: a feed of item movements, and the file behind it.
//!
//! ## Two questions, asked in order
//!
//! `history.jsonl` carries nine record types and they do not belong to one audience, so reaching a
//! feed and reading all of it are separate decisions:
//!
//! 1. **May this viewer reach the feed at all?** `may_see_tracker`, the same rule and the same
//!    per-room policy the tracker uses. A race room's feed is behind a login exactly as its
//!    tracker is.
//! 2. **How much do they get?** [`room::JournalPolicy`], per room. `disabled` is staff-only,
//!    `feed` is what happened in the *games* with everything else withheld and counted, `chat` is
//!    that plus [`CHAT_KINDS`] for the room's participants, `full` is the file as written plus the
//!    download.
//!
//! An organizer reads everything under all four, so the column names what the tier below them
//! gets. **The line `feed` draws is gameplay against the room's operation**: item movements, the
//! Link conventions, goals, and a world released or collected in bulk: the wall of *"X sent Y to Z
//! (location)"* the room already broadcasts to every unfiltered client, plus the lines that explain
//! why one suddenly emptied into it. The rest (`chat` above all, every line anybody typed, and the
//! moderation and configuration beside it) is the part a room may reasonably want to keep among its
//! participants, or may not.
//!
//! One field crosses that line inside a record it is otherwise on the right side of, and is the only
//! place this module narrows rather than withholds: see [`PUBLIC_BULK_FIELDS`].
//!
//! **Why this is a room's decision rather than a constant.** The feed link is rendered on the room
//! page wherever the tracker link is, so the people holding it are the people holding the room
//! link, which for most rooms means withholding the history protects nobody and only makes the
//! ordinary case need a setting change. For a streamed race it is the opposite. Neither answer is
//! right for every room, and a single default was wrong for one of them whichever way it pointed.
//!
//! **Half of this is not expressible.** If the download served the file while the socket filtered
//! it, the filter would be decorative: the file is *where the withheld records are*. So `full`
//! opens both and the rest open neither, and there is no arm that opens one.
//!
//! ## Talking back
//!
//! On a `chat` or `full` room, somebody holding a slot may also speak as it: see [`chat`]. It is
//! addressed by the feed's id like everything else here, and goes through the command queue because
//! this tier has no route to a room.
//!
//! ## This module previously said the opposite, and the mistake is worth keeping
//!
//! An earlier version of this file asserted the journal held "exactly three record types, `check`,
//! `options` and `gap`, with no chat, no hints and no cheats anywhere in it", and used that to put
//! the whole file at the tracker tier. It was read off a real 250 MB journal from the dev cluster.
//!
//! **The file was accurate and unrepresentative.** It was produced by `room-load`, a synthetic
//! client that sends `LocationChecks` and `StatusUpdate` and nothing else, so the only records it
//! could ever contain are the ones a robot can generate. An empty category in a sample is not an
//! absent category in a format, and the sample was drawn from something with no mouth. pahoa caught
//! it before it shipped.
//!
//! The rule that follows: **a format is read from the code that writes it**, and a corpus is
//! evidence about a corpus. `JournalEvent`'s constructors in `pahoa-room/src/effect.rs` are the
//! authority, and [`PUBLIC_KINDS`] is transcribed against them rather than against a file.

use rocket::form::Form;
use rocket::response::stream::ByteStream;
use rocket::response::{self, Responder};
use rocket::serde::json::Json;
use rocket::{FromForm, Request, Response, Route, State, get, http::Header, post, routes};
use rocket_ws as ws;

use puna_core::artifact::names;
use puna_core::ids::CommandId;
use puna_core::model::command::{self, CommandRow};
use puna_core::model::member::RoomRole;
use puna_core::model::names::slot_locations;
use puna_core::model::{room, slot};

use crate::auth::{LoggedInSession, Session};
use crate::commands::{self, Waiters};
use crate::error::{Result, not_found};
use crate::journal;
use crate::params::JournalParam;
use crate::routes::rooms::resolve_role;
use crate::routes::tracker::{NameCache, names_for};
use crate::tpl::TplContext;
use crate::{DataDir, Pool};

pub fn routes() -> Vec<Route> {
    routes![page, download, feed, chat, chat_status, slot_names]
}

/// How often a follower looks for new records.
///
/// The floor is what pahoa's writer can deliver rather than anything about this loop: records reach
/// the file when its buffer flushes, so polling faster than that only spends syscalls to find
/// nothing. A second is comfortably below any flush cadence and is imperceptible to a reader.
const POLL: std::time::Duration = std::time::Duration::from_secs(1);

/// How often the server pings an idle feed.
///
/// **Not optional.** The route runs behind Envoy, which applies a stream idle timeout and will close
/// a connection that has said nothing, and a journal feed on a quiet room says nothing for minutes
/// at a time, which is its normal condition rather than an edge case. The server pings because the
/// server is the side that knows the connection is meant to stay open; a browser will answer a ping
/// without any script running.
const PING: std::time::Duration = std::time::Duration::from_secs(30);

/// The heartbeat's frame, named once so what is sent and what is counted are the same string.
const HEARTBEAT_FRAME: &str = r#"{"kind":"heartbeat"}"#;

/// Record types a viewer at the `feed` tier may see.
///
/// **Transcribed from pahoa's `docs/journal.md`**, which is the authoritative table, not from a
/// corpus. See the module note. Every entry here describes *a cross-game effect landing on
/// somebody*, which is the thing this feed is for:
///
///   * `check`: an item moved. The wall of "X sent Y to Z", and the reason the page exists.
///   * `gap`: pahoa's own marker that records were dropped. **Never filtered under any policy**:
///     it is the only evidence the history is incomplete, and a viewer that dropped it would
///     present a partial history as a whole one.
///   * `deathlink`, `traplink`: two of upstream's three link conventions. A link is the same kind
///     of event as a check: discrete, player-affecting and cross-game, and *"why did I get a trap I
///     never earned"* is exactly what a feed is opened to answer. DeathLink was only ever the
///     popular one rather than the only one, so both are carried and both lead their line with the
///     convention's name.
///
///     **`ringlink` is the third and is deliberately absent**, since 2026-09-07. It is not an
///     editorial judgment about which conventions matter, which is what the earlier wording here
///     warned against: it fires on a counter changing rather than on a discrete event, so a room
///     running a game that uses it would bury a history in records nobody opens a feed to read.
///     pahoa stopped journaling it on those grounds and no production journal had ever carried one,
///     which is what made removing the renderer with it cheap. Being out of this list is what keeps
///     the two consistent: a record that turned up anyway is treated as any kind this build does
///     not know, withheld here and rendered raw for an organizer, which is the fail-closed default.
///
///     It is still a real bounce tag on the wire and `model::filter`'s `BOUNCE_TAGS` still offers
///     it. **What a room may FILTER is a different question from what its history records**, and
///     collapsing the two would quietly remove an organizer's ability to thin RingLink traffic.
///
///   * `goal`: a slot finished. pahoa writes it **before** the auto-release and auto-collect it
///     triggers, deliberately, so the flood of `check` records those produce sits underneath the
///     line that explains them. Withholding it left a public feed where a world empties out for no
///     stated reason, which is the one thing a reader most wants explained.
///
///   * `release`, `collect`: a world's items sent out, or pulled in, in bulk. Each is written
///     **before** the checks it produces, the same ordering `goal` follows, so the flood sits under
///     the line that explains it.
///
///     These did not exist until pahoa added them at Puna's request. Before that a release reached
///     this feed only as its checks, and the announcement everybody knows, *"X has released all
///     remaining items from their world."*, was broadcast as a `PrintJSON` and never journaled at
///     all. Worth keeping because the obvious place to look for it was `chat`, and `chat` is
///     player-typed `Say` only: an in-game `!release` recorded what somebody TYPED, identically
///     whether the room carried it out or refused it.
///
/// Everything else is withheld from a `feed` viewer and counted. That is the whole list of what a
/// room's participants said and did to each other rather than to each other's *games*: `chat`,
/// `admin`, `cheat`, `hints`, `connected`, `disconnected`, `tags_changed`, `started`, `stopped`,
/// `options`, `option_changed`, `slot_password_changed`.
///
/// **pahoa proposed a wider set**: `started`, `stopped`, `goal` and `disconnected`. `goal` is now
/// taken, on its own merits above. The other three are not: they are true statements about the
/// room's *operation* rather than about play, and a room that wants them public has `full` to say
/// so.
pub const PUBLIC_KINDS: [&str; 7] = [
    "check",
    "gap",
    "deathlink",
    "traplink",
    "goal",
    "release",
    "collect",
];

/// What a participant of a `chat` room sees on top of [`PUBLIC_KINDS`].
pub const CHAT_KINDS: [&str; 3] = ["chat", "connected", "disconnected"];

/// Fields of a `release` or `collect` that a viewer below [`Visibility::Everything`] may see.
///
/// **`trigger` is deliberately absent**, and this is a decision against pahoa's own recommendation
/// rather than an oversight. Their letter argued for rendering it: `goal`, `admin`, `player` and
/// `group` carry no operator text, and *"gave up on their world"* reads differently from *"an
/// organizer cleared it"*. Both true, and that is exactly why it is withheld at this tier. The
/// distinction is about the ROOM'S OPERATION, which is the line `feed` draws everywhere else: a
/// public feed says a world was released; who decided to release it is the organizers' business.
///
/// **An organizer keeps it**, because discriminating costs one parameter here and the record is
/// already in front of us, so the narrowing applies where the argument for it applies, rather than
/// to everyone because that was simpler to write.
///
/// **An allowlist, not a blocklist**, so the omission survives pahoa adding a field. A blocklist
/// naming `trigger` would pass through whatever arrives next (an operator's reason, say), which is
/// the direction this module refuses everywhere else. The cost is that a genuinely useful new field
/// is invisible to the public tier until somebody adds it here, which is a change that gets
/// noticed; the other failure is silent.
const PUBLIC_BULK_FIELDS: [&str; 6] = ["type", "at", "team", "slot", "player", "items"];

/// One record as this viewer may see it.
///
/// Almost always the record unchanged: visibility is a whole-record decision for every type but
/// two. `release` and `collect` are the exception: public, and narrowed to [`PUBLIC_BULK_FIELDS`]
/// for everybody below [`Visibility::Everything`].
///
/// Takes the record by value and returns it, so a caller cannot go on holding the unnarrowed one by
/// accident.
fn as_seen(event: serde_json::Value, visibility: Visibility) -> serde_json::Value {
    if visibility == Visibility::Everything {
        return event;
    }
    let bulk = event
        .get("type")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|kind| kind == "release" || kind == "collect");
    if !bulk {
        return event;
    }

    let serde_json::Value::Object(fields) = event else {
        // A record claiming one of those types and not being an object is a shape this build does
        // not understand, so nothing of it is forwarded.
        return serde_json::json!({});
    };
    serde_json::Value::Object(
        fields
            .into_iter()
            .filter(|(name, _)| PUBLIC_BULK_FIELDS.contains(&name.as_str()))
            .collect(),
    )
}

/// How much of the history this viewer gets.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Visibility {
    /// What happened in the games: items, Links, goals, and bulk releases and collects, the last
    /// two without their `trigger`. Anyone the room's `tracker_policy` admits. See [`PUBLIC_KINDS`]
    /// and [`PUBLIC_BULK_FIELDS`].
    Feed,
    /// That and [`CHAT_KINDS`]. A participant of a `chat` room.
    Chat,
    /// The file as written. Organizers.
    Everything,
}

impl Visibility {
    /// Whether this viewer may be sent one record.
    ///
    /// Below [`Self::Everything`] this fails closed: a record with no `type`, or a `type` this build
    /// has never heard of, is withheld. A feed built today must not start publishing whatever pahoa
    /// adds tomorrow.
    fn admits(self, event: &serde_json::Value) -> bool {
        let Some(kind) = event.get("type").and_then(serde_json::Value::as_str) else {
            return self == Self::Everything;
        };
        match self {
            Self::Everything => true,
            Self::Chat => PUBLIC_KINDS.contains(&kind) || CHAT_KINDS.contains(&kind),
            Self::Feed => PUBLIC_KINDS.contains(&kind),
        }
    }

    /// What the page's status line says this feed is limited to, or nothing where it is not.
    fn scope(self) -> &'static str {
        match self {
            Self::Feed => "gameplay only",
            Self::Chat => "gameplay and chat",
            Self::Everything => "",
        }
    }
}

/// Resolve the room and decide how much of its history this viewer may read.
///
/// One function for every route, so the page cannot offer a feed the socket refuses or a download
/// the page would not link. `404` rather than `403` for a refusal, matching the tracker: the room's
/// existence is not the secret, but under a `disabled` policy neither is anything else, and a
/// distinguishable refusal is a probe oracle.
///
/// **Both gates answer the same `404`**, and that is what keeps `journal_policy` from being an
/// oracle in its own right: a viewer refused by the room's tracker policy and one refused by its
/// journal policy cannot tell which of the two turned them away, so neither refusal reports a
/// setting to somebody who is not entitled to read it.
async fn readable(
    conn: &mut diesel_async::AsyncPgConnection,
    session: &Session,
    id: JournalParam,
    tag: &crate::http_metrics::RoomTag,
) -> Result<(room::Room, Visibility)> {
    // **Resolved by the feed's own id, never the room's.** That is the whole reason the column
    // exists: `/journal/<id>` is the link handed to a stream chat, and the room it belongs to must
    // not be recoverable from it.
    let room = room::by_journal_id(conn, id.0)
        .await?
        .ok_or_else(|| not_found("no such feed"))?;
    let role = resolve_role(conn, session, room.id).await?;
    let owns_a_slot = match session.user_id {
        Some(user_id) => slot::owns_a_slot(conn, room.id, user_id).await?,
        None => false,
    };
    if !room::may_see_tracker(room.tracker_policy, role.is_some(), owns_a_slot) {
        return Err(not_found("this room's history is not available"));
    }
    let visibility = visibility_for(role, owns_a_slot, room.journal_policy)
        .ok_or_else(|| not_found("this room's history is not available"))?;
    // **The feed's id is not the room's**, so this is the only place a request under `/journal/`
    // can be attributed to a room at all. A PARAMETER rather than something a handler remembers to
    // call: all three of this function's callers had to be visited to add it.
    tag.set(room.id);
    Ok((room, visibility))
}

/// How much of the history a role may read under a room's policy.
///
/// Its own function so the rule is testable without a database and stated once: the page, the
/// socket and the download all reach it through [`readable`], so none of them can hold a different
/// opinion about what a viewer is owed.
///
/// **`None` is a refusal, not a default.** Returning [`Visibility::Feed`] for a `disabled` room
/// would be the quietest possible way to widen this: every caller would go on working, and the
/// setting would appear in the UI doing nothing.
///
/// **Organizer, not helper**, for the tier that reads regardless: the file carries every line
/// anybody typed in the room, and M20's line puts "who is trusted with the room" on the
/// organizer's side of it. A helper is bound by the room's policy like anybody else.
pub(crate) fn visibility_for(
    role: Option<RoomRole>,
    owns_a_slot: bool,
    policy: room::JournalPolicy,
) -> Option<Visibility> {
    if role.is_some_and(|r| r >= RoomRole::Organizer) {
        return Some(Visibility::Everything);
    }
    match policy {
        room::JournalPolicy::Disabled => None,
        room::JournalPolicy::Feed => Some(Visibility::Feed),
        // A participant is staff or a slot holder, as everywhere else. Anybody else holding the
        // link is the audience it was shared with, and gets the gameplay.
        room::JournalPolicy::Chat if role.is_some() || owns_a_slot => Some(Visibility::Chat),
        room::JournalPolicy::Chat => Some(Visibility::Feed),
        room::JournalPolicy::Full => Some(Visibility::Everything),
    }
}

#[derive(askama::Template, askama_web::WebTemplate)]
#[template(path = "rooms/journal.html")]
pub struct JournalTemplate {
    base: TplContext,
    room: room::Room,
    /// Bytes on disk, so the page can say what the download costs before somebody starts it. `None`
    /// when the room has never been started and the file does not exist yet.
    size: Option<u64>,
    /// Whether to offer the whole-file download at all. Decided here, never in markup: the file
    /// carries chat, and a template cannot prove it did not render a link.
    may_download: bool,
    /// Whether this viewer is being sent more than the gameplay records.
    ///
    /// **Its own field rather than a second reading of `may_download`**: one decides whether a link
    /// to the file is offered, the other whether a *view* control has anything to hide, and a
    /// participant of a `chat` room is the viewer for whom they differ.
    sees_more_than_gameplay: bool,
    /// See [`Visibility::scope`].
    scope: &'static str,
    /// [`PUBLIC_KINDS`], space separated, for the page's gameplay-only filter.
    ///
    /// **Rendered from the constant rather than retyped in JavaScript.** The filter is a client-side
    /// approximation of what the `feed` tier is sent, and the failure mode of two lists is
    /// one-directional and quiet: a kind pahoa adds and this module publishes would be *hidden* by
    /// a stale copy in the browser, on a page whose entire promise is that it omits no history.
    gameplay_kinds: String,
    /// The slot numbers this viewer holds in this room, space separated. Empty for anybody who
    /// holds none, which is what decides whether the personal filter is offered at all: see
    /// [`slot::owned_in_room`].
    my_slots: String,
    /// The slots this viewer may speak as, from here. Empty offers no chat input.
    chat_slots: Vec<slot::OwnedSlot>,
    max_chat: usize,
}

#[get("/journal/<id>")]
async fn page(
    id: JournalParam,
    session: Session,
    pool: &State<Pool>,
    data_dir: &State<DataDir>,
    tag: &crate::http_metrics::RoomTag,
) -> Result<JournalTemplate> {
    let mut conn = pool.get().await?;
    let (room, visibility) = readable(&mut conn, &session, id, tag).await?;
    let size = tokio::fs::metadata(journal::path(&data_dir.0, room.id))
        .await
        .ok()
        .map(|m| m.len());

    // Only for somebody signed in and holding a slot here. An anonymous viewer has no slots to be
    // personal about, and the query is skipped rather than run to learn that.
    let my_slots = match session.user_id {
        Some(user_id) => slot::owned_in_room(&mut conn, room.id, user_id).await?,
        None => Vec::new(),
    };

    let numbers = my_slots
        .iter()
        .map(|s| s.slot_number.to_string())
        .collect::<Vec<_>>()
        .join(" ");
    let chat_slots = if room.journal_policy.allows_chat() {
        my_slots
    } else {
        Vec::new()
    };

    Ok(JournalTemplate {
        base: TplContext::new(&session),
        room,
        size,
        may_download: visibility == Visibility::Everything,
        sees_more_than_gameplay: visibility != Visibility::Feed,
        scope: visibility.scope(),
        gameplay_kinds: PUBLIC_KINDS.join(" "),
        my_slots: numbers,
        chat_slots,
        max_chat: command::MAX_CHAT_CHARS,
    })
}

#[derive(FromForm)]
struct ChatForm {
    slot: i32,
    text: String,
}

/// Why a slot may not say this, or `None` if it may.
///
/// Holding the slot is not the whole of it. Staff have two ways of keeping a holder out of their
/// own game, and a line sent from here must not be a way around either.
fn chat_refusal(
    user: i64,
    slot: &slot::Slot,
    auth: room::SlotAuth,
    text: &str,
) -> Option<&'static str> {
    if slot.owner_id != Some(user) {
        return Some("That is not your slot.");
    }
    if slot.locked_at.is_some() {
        return Some("This slot has been locked by the room's staff.");
    }
    // A withheld password is a start gate. Talking is harmless before it lifts; `!release` is not.
    if auth == room::SlotAuth::PerSlot && slot.password_hidden && text.starts_with('!') {
        return Some(
            "Commands are not available until the room's staff release this slot's password.",
        );
    }
    None
}

fn said(ok: bool, pending: bool, lines: Vec<String>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "ok": ok, "pending": pending, "lines": lines }))
}

/// The answer to a line that has not finished, and where to ask again.
fn unfinished(id: CommandId) -> Json<serde_json::Value> {
    let mut answer = said(false, true, Vec::new());
    answer.0["id"] = id.to_string().into();
    answer
}

/// What the sender is told about a finished line.
///
/// Only the room's own words and the dispatcher's "not running" are repeated. A transport error
/// names the room's address, which this page is built never to carry.
fn chat_answer(row: &CommandRow) -> Json<serde_json::Value> {
    let lines = row
        .result
        .as_ref()
        .map(|r| r.output.clone())
        .unwrap_or_default();
    match row.state.as_str() {
        "ok" => {
            let ok = row.result.as_ref().is_some_and(|r| r.ok);
            let lines = if !ok && lines.is_empty() {
                vec!["The room did not accept that.".to_string()]
            } else {
                lines
            };
            said(ok, false, lines)
        }
        "rejected" => said(false, false, row.error.clone().into_iter().collect()),
        _ if room_refused(row.error.as_deref().unwrap_or_default()) => said(
            false,
            false,
            vec![
                "The room could not take that message. It may be running a version that does not \
                 accept chat from here."
                    .to_string(),
            ],
        ),
        // The connection failed, or the process holding it went away. Either can happen after the
        // room acted, so this must not read as "not sent" and invite a second `!hint`.
        _ => {
            let mut answer = said(
                false,
                false,
                vec![
                    "The connection to the room was lost, so that may or may not have been sent. \
                     Check the feed before trying again."
                        .to_string(),
                ],
            );
            answer.0["uncertain"] = true.into();
            answer
        }
    }
}

/// Whether a failure is the room's own refusal, and so certainly nothing happened.
fn room_refused(error: &str) -> bool {
    error.starts_with("the room answered 4") || error.starts_with("the room is rate limiting")
}

/// Say something as one of your slots.
///
/// A refusal is an ordinary `200` carrying a sentence, since the caller is a script with somewhere
/// to show it. Only the two gates in front of the feed itself answer with a status.
#[post("/journal/<id>/chat", data = "<form>")]
async fn chat(
    id: JournalParam,
    form: Form<ChatForm>,
    session: LoggedInSession,
    pool: &State<Pool>,
    waiters: &State<std::sync::Arc<Waiters>>,
    tag: &crate::http_metrics::RoomTag,
) -> Result<Json<serde_json::Value>> {
    let refuse = |why: &str| Ok(said(false, false, vec![why.to_string()]));

    let mut conn = pool.get().await?;
    let (room, _) = readable(&mut conn, session.session(), id, tag).await?;
    if !room.journal_policy.allows_chat() {
        return refuse("This room's feed does not accept chat.");
    }

    let text = match command::chat_line(&form.text) {
        Ok(text) => text,
        Err(why) => return refuse(why),
    };
    let user = session.user_id();
    let Some(slot) = slot::get(&mut conn, room.id, form.slot).await? else {
        return refuse("That is not your slot.");
    };
    if let Some(why) = chat_refusal(user, &slot, room.slot_auth, &text) {
        return refuse(why);
    }

    let Some(queued) =
        command::enqueue_chat(&mut conn, room.id, user, slot.slot_number, text).await?
    else {
        return refuse("You are sending messages too quickly. Wait a few seconds.");
    };
    // Released before the wait, which can last seconds.
    drop(conn);

    Ok(
        match commands::wait_for(pool, waiters.inner(), queued).await {
            Some(row) => chat_answer(&row),
            None => unfinished(queued),
        },
    )
}

/// What became of a line that had not finished when it was sent.
///
/// Waits as long as sending does, so the page asks again a few times rather than a few hundred. For
/// its sender alone: the row may hold replies meant for nobody else.
#[get("/journal/<id>/chat/<line>")]
async fn chat_status(
    id: JournalParam,
    line: &str,
    session: LoggedInSession,
    pool: &State<Pool>,
    waiters: &State<std::sync::Arc<Waiters>>,
    tag: &crate::http_metrics::RoomTag,
) -> Result<Json<serde_json::Value>> {
    let unknown = || not_found("no such line");
    let line: CommandId = line.parse().map_err(|_| unknown())?;

    let mut conn = pool.get().await?;
    let (room, _) = readable(&mut conn, session.session(), id, tag).await?;
    command::expire_chat(&mut conn).await?;
    let row = command::get(&mut conn, line).await?.ok_or_else(unknown)?;
    if !is_line_of(&row, room.id, session.user_id()) {
        return Err(unknown());
    }
    drop(conn);

    if row.is_finished() {
        return Ok(chat_answer(&row));
    }
    Ok(
        match commands::wait_for(pool, waiters.inner(), line).await {
            Some(row) => chat_answer(&row),
            None => unfinished(line),
        },
    )
}

/// Whether a queue row is a chat line this person sent this room.
fn is_line_of(row: &CommandRow, room: puna_core::ids::RoomId, user: i64) -> bool {
    row.room_id == room
        && row.requested_by == user
        && matches!(row.command, command::RoomCommand::Chat { .. })
}

/// What a slot could be hinting at: its game's items, or its own world's locations.
///
/// The game is the one the room resolves the command in. Locations are narrowed to the slot's own
/// world, since the game's table also names those its options left out; a generation with no list
/// for the slot falls back to that table, and one with no names at all offers nothing.
async fn hintable(
    conn: &mut diesel_async::AsyncPgConnection,
    cache: &NameCache,
    generation: puna_core::ids::GenerationId,
    slot: &slot::Slot,
    kind: &str,
    typed: &str,
) -> Result<Option<Vec<String>>> {
    let games = names_for(conn, cache, generation).await?;
    let Some(game) = games.get(&slot.game) else {
        return Ok(Some(Vec::new()));
    };
    let found = match kind {
        "item" => names::suggest(game.items.values(), typed),
        "location" => match slot_locations(conn, generation, slot.slot_number).await? {
            Some(ids) => names::suggest(ids.iter().filter_map(|id| game.locations.get(id)), typed),
            None => names::suggest(game.locations.values(), typed),
        },
        _ => return Ok(None),
    };
    Ok(Some(found.into_iter().map(str::to_string).collect()))
}

/// Names for the chat input's `!hint` and `!hint_location`.
///
/// For whoever may speak as the slot, addressed by the feed's id. Every refusal is the same `404`.
#[get("/journal/<id>/slot/<number>/names?<kind>&<q>")]
#[allow(clippy::too_many_arguments)]
async fn slot_names(
    id: JournalParam,
    number: i32,
    kind: &str,
    q: &str,
    session: LoggedInSession,
    pool: &State<Pool>,
    cache: &State<NameCache>,
    tag: &crate::http_metrics::RoomTag,
) -> Result<Json<serde_json::Value>> {
    let refused = || not_found("no names here");

    let mut conn = pool.get().await?;
    let (room, _) = readable(&mut conn, session.session(), id, tag).await?;
    if !room.journal_policy.allows_chat() {
        return Err(refused());
    }
    let slot = slot::get(&mut conn, room.id, number)
        .await?
        .filter(|slot| slot.owner_id == Some(session.user_id()))
        .ok_or_else(refused)?;

    let names = hintable(&mut conn, cache, room.generation_id, &slot, kind, q)
        .await?
        .ok_or_else(refused)?;
    Ok(Json(serde_json::json!({ "names": names })))
}

/// A streamed, gzipped journal with a filename attached.
///
/// Hand-rolled rather than `#[derive(Responder)]`, which cannot hold a `ByteStream!`: the macro
/// produces an opaque type and a struct field has to be nameable. Building the response here is
/// three lines and keeps the body a stream rather than a `Vec`, which is the whole point.
struct Journal {
    blocks: tokio::sync::mpsc::Receiver<Vec<u8>>,
    filename: String,
}

impl<'r> Responder<'r, 'r> for Journal {
    fn respond_to(self, request: &'r Request<'_>) -> response::Result<'r> {
        let mut blocks = self.blocks;
        let body = ByteStream! {
            while let Some(block) = blocks.recv().await {
                yield block;
            }
        };
        Response::build_from(body.respond_to(request)?)
            .header(rocket::http::ContentType::new("application", "x-ndjson"))
            .header(Header::new(
                "Content-Disposition",
                format!("attachment; filename=\"{}\"", self.filename),
            ))
            // The body is gzip and the resource is JSONL, so the browser inflates it and saves
            // `.jsonl`. Set by hand rather than naming the file `.gz`, so what lands on disk is the
            // thing the page offered.
            .header(Header::new("Content-Encoding", "gzip"))
            .ok()
    }
}

/// The whole journal, gzipped on the way out.
///
/// **Streamed and never buffered**, which is not a style preference: these files are routinely
/// hundreds of megabytes (250 MB on the cluster's load-test rooms), and reading one into a `Vec`
/// the way the patch route does would be a quarter of a gigabyte of web-tier memory per click.
///
/// Gzipped because it is worth 7.5× on real data (48.8 MiB of records became 6.5 MiB) and because
/// this is ordinary HTTP, where compression is available, unlike the feed below, which cannot have
/// it. The encoder runs on a blocking thread and hands finished blocks to the response, so a slow
/// client backs the work up rather than occupying a runtime worker with it.
#[get("/journal/<id>/download")]
async fn download(
    id: JournalParam,
    session: Session,
    pool: &State<Pool>,
    data_dir: &State<DataDir>,
    tag: &crate::http_metrics::RoomTag,
) -> Result<Journal> {
    let mut conn = pool.get().await?;
    let (room, visibility) = readable(&mut conn, &session, id, tag).await?;
    // **The file is where the withheld records are**, so it goes only to a viewer entitled to all
    // of them: an organizer, or anybody at all on a `full` room. Serving it to a `Feed` viewer
    // would hand over precisely what the socket just filtered, which is the one combination
    // `JournalPolicy` deliberately cannot express. `404` rather than `403`, so a refusal says
    // nothing a probe could use, the same answer the gates above give.
    if visibility != Visibility::Everything {
        return Err(not_found("this room's history is not available"));
    }
    let path = journal::path(&data_dir.0, room.id);

    if !tokio::fs::try_exists(&path).await.unwrap_or(false) {
        return Err(not_found(
            "this room has no history yet. A journal is written while the room runs.",
        ));
    }

    // A bounded channel is the backpressure: the encoder blocks once the client is a few blocks
    // behind, so a paused download stops reading the file rather than filling memory with it.
    let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(4);
    let for_log = path.clone();
    std::thread::spawn(move || {
        use std::io::Read;
        let Ok(file) = std::fs::File::open(&path) else {
            return;
        };
        let mut encoder = flate2::read::GzEncoder::new(
            std::io::BufReader::new(file),
            flate2::Compression::fast(),
        );
        let mut block = vec![0u8; 64 * 1024];
        loop {
            match encoder.read(&mut block) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.blocking_send(block[..n].to_vec()).is_err() {
                        // The reader went away mid-download, which is ordinary.
                        break;
                    }
                }
                Err(error) => {
                    tracing::warn!(path = %for_log.display(), %error, "journal download failed");
                    break;
                }
            }
        }
    });

    Ok(Journal {
        blocks: rx,
        filename: download_name(&room),
    })
}

/// What the saved file is called.
///
/// **Never the room's id.** The whole point of the feed having an id of its own is that holding the
/// link does not hand over the room, and a `Content-Disposition` naming `room.id` would have put it
/// back, in a file that outlives the page and gets forwarded. That is the same class of leak as a
/// tracker page rendering the room's address: the capability escapes through the artifact rather
/// than through the URL.
///
/// The room's **name** is fine and is what a person wants when three of these are in one downloads
/// folder: it is already rendered on this page and on the public room page, and it names nothing
/// that can be navigated to. Sanitized the way patch downloads are: an allowlist, with no `.` at
/// all, so `..` and a leading dot are unspellable rather than merely filtered.
fn download_name(room: &room::Room) -> String {
    let stem: String = room
        .name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let stem = stem.trim_matches('-');
    if stem.is_empty() {
        "feed.jsonl".to_string()
    } else {
        format!("{stem}-feed.jsonl")
    }
}

/// Where a viewer wants the replay to start.
///
/// Named `Anchor` rather than `From`, which would shadow the trait, and `FeedRequest` rather than
/// `Request`, which is Rocket's.
#[derive(serde::Deserialize, Default)]
struct Anchor {
    /// The last N records. Capped server-side.
    lines: Option<usize>,
    /// Or everything at or after this instant, in unix seconds.
    at: Option<f64>,
    /// Or everything after this byte offset, **what a RECONNECT sends**, being the `cursor` the
    /// page already has.
    ///
    /// A byte offset rather than the `at` beside it, because this one has to join exactly: `since`
    /// is inclusive and several records routinely share a timestamp, so resuming by instant would
    /// re-send whatever tied with the last line on the page. The offset is the position `read_from`
    /// already follows with, so a resume is the same read the follow loop makes, once.
    after: Option<journal::Cursor>,
}

#[derive(serde::Deserialize, Default)]
struct FeedRequest {
    from: Option<Anchor>,
    /// Page **backwards**: the records immediately before this byte offset.
    ///
    /// Sent repeatedly by the page's window control, each time with the `start` the previous answer
    /// reported, until the window is full or that reaches zero. The server holds no per-viewer
    /// position (the offset the client returns *is* the position), so a viewer that reconnects
    /// mid-backfill simply carries on, and two tabs backfilling at once cost nothing between them.
    before: Option<u64>,
    /// How many records that page may carry. Clamped to [`journal::MAX_REPLAY_LINES`], and absent
    /// means the full page, which is what a client predating this field asks for.
    ///
    /// **A backfill is not always a whole page's worth.** A reader widening the page's window from
    /// 500 lines to 1,000 needs five hundred records; serving five thousand would put nine tenths
    /// of them across an uncompressed socket to be trimmed off the top of the document on arrival.
    /// The cap on the far side is what makes the difference visible: whatever does not fit is
    /// dropped immediately, so the extra is pure cost at both ends.
    lines: Option<usize>,
}

/// How many records one backfill page may carry.
///
/// **Never zero, whatever was asked for.** A page of no records reports `start: 0`, which is how the
/// client learns it has reached the beginning of the file and stops walking. Answering that to a
/// viewer in the middle of a 250 MB history would stop a walk that had not finished, somewhere
/// arbitrary and with nothing saying why: on the page it is indistinguishable from a room that
/// simply has no more history.
///
/// Its own function so the rule has one definition and a test can reach it, since the loop it is
/// called from is an open socket. [`journal::before`] honors a zero faithfully, and is right to.
fn backfill_size(asked: Option<usize>) -> usize {
    asked
        .unwrap_or(journal::MAX_REPLAY_LINES)
        .clamp(1, journal::MAX_REPLAY_LINES)
}

/// The live feed: replay from a point, then follow.
///
/// The client speaks first, naming where to start; a client that says nothing within a moment gets
/// the default tail, so a viewer whose script failed to send still sees a page with history on it.
/// The first read a feed makes, from whatever the client anchored on.
///
/// **A resume can decline to be one, and `start` is how it says so.** `read_from` is uncapped (the
/// follow loop calls it every poll, so its increments are a handful of lines), but a resume's gap is
/// however long the viewer was away, and a laptop that slept through a mass release would ask for
/// six figures of records in one frame. Past the cap this serves a fresh tail instead.
///
/// So the contract with the page is: **`start == after` means the resume joined**, and anything else
/// means it got a tail and must replace what it is showing rather than extend it. The other fallback
/// rides the same signal for free: `read_from` already answers a truncated file (a room whose save
/// was reset) with a tail, and that tail's `start` is not the offset asked for either.
///
/// Falling back *silently* is the shape being avoided. Either fallback appended to a page that kept
/// its lines is a hole in the middle of the feed with nothing marking it, which is the failure this
/// module's own history is about: an incomplete record that does not announce itself.
fn opening_replay(path: &std::path::Path, from: &Anchor) -> std::io::Result<journal::Replay> {
    match (from.after, from.at) {
        (Some(after), _) => {
            let replay = journal::read_from(path, after)?;
            if replay.lines.len() > journal::MAX_REPLAY_LINES {
                journal::tail(path, journal::DEFAULT_REPLAY_LINES)
            } else {
                Ok(replay)
            }
        }
        (None, Some(at)) => journal::since(path, at),
        (None, None) => journal::tail(path, from.lines.unwrap_or(journal::DEFAULT_REPLAY_LINES)),
    }
}

#[get("/journal/<id>/feed")]
async fn feed(
    id: JournalParam,
    ws: ws::WebSocket,
    session: Session,
    pool: &State<Pool>,
    data_dir: &State<DataDir>,
    shutdown: rocket::Shutdown,
    tag: &crate::http_metrics::RoomTag,
) -> Result<ws::Channel<'static>> {
    let mut conn = pool.get().await?;
    // **Authorized before the upgrade**, so a refused viewer gets an ordinary 404 rather than an
    // open socket that says nothing.
    let (room, visibility) = readable(&mut conn, &session, id, tag).await?;
    let path = journal::path(&data_dir.0, room.id);
    // **Held for the life of the socket and incremented per frame**, because that is where this
    // room's feed traffic actually is: the upgrade's own response body is empty, and everything
    // below flows afterwards over a connection the fairing never sees again. Counted as each frame
    // goes out rather than at the end, since a feed connection lives for hours and a redeploy ends
    // every one of them at once, which is exactly when the bytes are worth having.
    let sent = crate::http_metrics::feed_bytes(room.id);

    Ok(ws.channel(move |mut stream| {
        Box::pin(async move {
            use rocket::futures::{SinkExt, StreamExt};

            // A client that never speaks still gets a page with history on it.
            let request: FeedRequest = match tokio::time::timeout(
                std::time::Duration::from_secs(5),
                stream.next(),
            )
            .await
            {
                Ok(Some(Ok(ws::Message::Text(text)))) => {
                    serde_json::from_str(&text).unwrap_or_default()
                }
                Ok(Some(Err(_)) | None) => return Ok(()),
                _ => FeedRequest::default(),
            };

            let from = request.from.unwrap_or_default();
            let opening = {
                let path = path.clone();
                tokio::task::spawn_blocking(move || opening_replay(&path, &from)).await
            };

            let mut cursor = match opening {
                Ok(Ok(replay)) => {
                    let cursor = replay.cursor;
                    let mut frame: serde_json::Value = serde_json::from_str(&batch(
                        "replay",
                        &replay,
                        cursor,
                        Some(replay.size),
                        visibility,
                    ))
                    .unwrap_or_default();
                    // **How often the page may expect to hear something, from the side that
                    // decides it.** The client's watchdog is a multiple of this. Hardcoding the
                    // number there instead would be two constants in two files that must agree,
                    // and the failure of that agreement is silent in the worse direction: a
                    // watchdog shorter than the heartbeat tears down a healthy connection on a
                    // timer.
                    frame["heartbeat_ms"] = (PING.as_millis() as u64).into();
                    let frame = frame.to_string();
                    sent.inc_by(frame.len() as u64);
                    if stream.send(ws::Message::Text(frame)).await.is_err() {
                        return Ok(());
                    }
                    cursor
                }
                // A room that has never run has no file, which is not an error worth closing over:
                // say so and follow, because the file appears the moment it starts.
                _ => {
                    let frame = r#"{"kind":"empty","message":"no history yet"}"#.to_string();
                    sent.inc_by(frame.len() as u64);
                    let _ = stream.send(ws::Message::Text(frame)).await;
                    0
                }
            };

            let mut poll = tokio::time::interval(POLL);
            let mut ping = tokio::time::interval(PING);
            ping.reset();

            // Cloned per connection, and a `Future` as well as a request guard: it resolves the
            // moment Rocket is asked to shut down, whether by SIGTERM or by anything else.
            let mut shutdown = shutdown;

            loop {
                tokio::select! {
                    biased;

                    // **The room's feed gets out of the way of a rollout, first.**
                    //
                    // `biased`, so this arm is checked before the others: a poll or a ping that ran
                    // first would spend a syscall on a connection that is about to close, and on a
                    // busy room the poll arm is ready every tick.
                    //
                    // Without this, an open feed holds a pod for the WHOLE grace period. Rocket's
                    // `CancellableIo` keeps doing ordinary I/O until `grace` expires and hyper's
                    // graceful shutdown waits for open connections, and a feed socket never
                    // completes on its own, that being the point of it. So a grace long enough for
                    // a download would be paid on every rollout by every reader, for nothing.
                    //
                    // Closing cleanly is also better for the page than being cut: the browser fires
                    // `close` at once rather than after a TCP timeout, so it redials in a few
                    // hundred milliseconds and resumes at its cursor. A reader sees the dot blink
                    // rather than a gap.
                    _ = &mut shutdown => {
                        let _ = stream.send(ws::Message::Close(Some(ws::frame::CloseFrame {
                            // 1001 "going away", which is what this is: the endpoint is shutting
                            // down and the client should reconnect. Not 1000, which reads as "we
                            // are done here" and invites a client to stay closed.
                            code: ws::frame::CloseCode::Away,
                            reason: "the server is restarting".into(),
                        }))).await;
                        return Ok(());
                    }
                    _ = poll.tick() => {
                        let path = path.clone();
                        let at = cursor;
                        let Ok(Ok(replay)) = tokio::task::spawn_blocking(move ||
                            journal::read_from(&path, at)).await else { continue };
                        if replay.lines.is_empty() {
                            continue;
                        }
                        cursor = replay.cursor;
                        let frame = batch("append", &replay, cursor, None, visibility);
                        sent.inc_by(frame.len() as u64);
                        if stream.send(ws::Message::Text(frame)).await.is_err() {
                            return Ok(());
                        }
                    }
                    _ = ping.tick() => {
                        // **Two frames, doing two different jobs, and the second is the one the
                        // page can act on.**
                        //
                        // The protocol Ping keeps the connection alive through Envoy, which closes
                        // an idle stream and a quiet room is idle by nature. A browser answers it
                        // itself, with no script running, which is exactly what makes it useless
                        // for detecting a dead link: **the WebSocket API exposes no ping or pong to
                        // JavaScript at all**, so a page cannot send one, cannot see one, and
                        // cannot tell a silent room from a black hole.
                        //
                        // Found by blocking the site with iptables: nothing was RESET, so TCP kept
                        // retransmitting into the void, the socket stayed open, `close` never
                        // fired, and the page sat on a green dot for five minutes. It recovered
                        // when the block lifted and a retransmission finally landed: the same
                        // connection catching up, never a reconnect.
                        //
                        // So the heartbeat is an ordinary text frame. It is the ONLY thing that
                        // reaches the page on a quiet room, which is what lets a watchdog there
                        // conclude anything.
                        if stream.send(ws::Message::Ping(Vec::new())).await.is_err() {
                            return Ok(());
                        }
                        // Counted like any other frame: on a quiet room it is the only traffic
                        // there is, and a feed that costs nothing should say so rather than show a
                        // flat zero that could equally mean the socket has died.
                        sent.inc_by(HEARTBEAT_FRAME.len() as u64);
                        if stream.send(ws::Message::Text(
                            HEARTBEAT_FRAME.to_string()
                        )).await.is_err() {
                            return Ok(());
                        }
                    }
                    incoming = stream.next() => match incoming {
                        Some(Ok(ws::Message::Close(_))) | Some(Err(_)) | None => return Ok(()),

                        // **A backfill page, on the same socket as the follow.** One connection
                        // rather than a second endpoint: the viewer is already authorized here, the
                        // tier is already decided, and a page walking backwards while records
                        // arrive at the bottom is exactly what the `select!` above makes free.
                        Some(Ok(ws::Message::Text(text))) => {
                            let request: FeedRequest =
                                serde_json::from_str(&text).unwrap_or_default();
                            let Some(end) = request.before else { continue };
                            let wanted = backfill_size(request.lines);

                            let path = path.clone();
                            let Ok(Ok(page)) = tokio::task::spawn_blocking(move ||
                                journal::before(&path, end, wanted)).await
                            else { continue };

                            // `start` rides every frame, and on an empty page it is the whole
                            // answer: zero is how a client learns it has reached the beginning of
                            // the file, and without it a backfill that found nothing would be asked
                            // for again forever.
                            let frame = batch("earlier", &page, cursor, None, visibility);
                            sent.inc_by(frame.len() as u64);
                            if stream.send(ws::Message::Text(frame)).await.is_err() {
                                return Ok(());
                            }
                        }

                        // A pong, or a frame this build has no use for.
                        _ => {}
                    }
                }
            }
        })
    }))
}

/// One frame of events, filtered to what this viewer may see.
///
/// **The filter is here rather than in the page**, and that is the whole tier. A viewer at the feed
/// tier is never *sent* a chat line, so no amount of reading the socket in a console recovers one,
/// where a client-side filter would be markup proving a negative, which this codebase has decided
/// twice already it cannot do.
///
/// Two rules about what does not get through:
///
/// * **A withheld record is counted, never silently dropped.** The frame carries `withheld`, so the
///   page can say that something happened without saying what. Hiding it outright would make an
///   incomplete history look complete, which is the exact failure pahoa's own `gap` record exists to
///   prevent.
/// * **An unrecognized type is withheld from the feed tier**, not passed through. That is the
///   opposite of the rule for the organizer view and deliberately so: a type this build has never
///   seen might be anything, and defaulting to "show it" on a public surface would mean the next
///   record pahoa adds is disclosed by a build that predates it. Fail closed and count it.
///
/// A line that will not parse *at all* still travels as `{"type":"unreadable"}` to an organizer,
/// because for them the point is fidelity; for the feed it is one more withheld record.
fn batch(
    kind: &str,
    replay: &journal::Replay,
    cursor: u64,
    size: Option<u64>,
    visibility: Visibility,
) -> String {
    let mut withheld = 0usize;
    let mut events: Vec<serde_json::Value> = Vec::with_capacity(replay.lines.len());
    let mut starts: Vec<journal::Cursor> = Vec::with_capacity(replay.lines.len());

    for (line, &at) in replay.lines.iter().zip(&replay.offsets) {
        let parsed = serde_json::from_str::<serde_json::Value>(line)
            .unwrap_or_else(|_| serde_json::json!({ "type": "unreadable", "raw": line }));

        // Pushed together, in the arm that decides, so the two lists cannot come out of step. A
        // record and the offset it begins at are one fact split across two arrays, and the array
        // is what keeps the offset OUT of the record: an event is pahoa's object, and a field of
        // Puna's own added to it is a name that could collide with theirs at any release.
        if visibility.admits(&parsed) {
            events.push(as_seen(parsed, visibility));
            starts.push(at);
        } else {
            withheld += 1;
        }
    }

    let mut frame = serde_json::json!({
        "kind": kind,
        "cursor": cursor,
        // **Where the page's oldest line begins, once it has trimmed the rest of this frame away.**
        // A viewer holds a window and drops the top of it as records arrive, so a single offset per
        // frame stops describing what is on screen within seconds; one per record is what lets the
        // page keep walking backwards from wherever it has got to.
        "starts": starts,
        // The frame's own boundary, which is `starts[0]` whenever there is one and still means
        // something when there is not: an empty backfill page reports zero, and that is how a client
        // learns it has reached the beginning of the file.
        "start": replay.start,
        "events": events,
    });
    if withheld > 0 {
        frame["withheld"] = withheld.into();
    }
    if let Some(size) = size {
        frame["size"] = size.into();
    }
    frame.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(kind: &str) -> String {
        format!(r#"{{"type":"{kind}","at":1.0,"text":"the quiet part","finder_name":"a"}}"#)
    }

    /// **Chat never reaches a viewer at the feed tier.**
    ///
    /// This is the test the whole module exists around, and it is here because the first version of
    /// this file got it wrong: it put the entire journal at the tracker tier on the belief that the
    /// file held item movements only. It does not (`chat` is player-typed free text, one record per
    /// line anybody says), and the belief came from a 250 MB sample produced by a synthetic client
    /// that can only check locations.
    ///
    /// So the assertion is deliberately about the *bytes on the wire* rather than about a flag: the
    /// filter is server-side precisely so that reading the socket in a browser console cannot
    /// recover what the tier withholds.
    #[test]
    fn a_public_viewer_is_never_sent_chat_or_anything_like_it() {
        // **Every type pahoa's `docs/journal.md` lists that is not in `PUBLIC_KINDS`**, which is
        // the whole point of enumerating them here rather than asserting the complement: a record
        // type added upstream and quietly admitted is the failure this guards, and a complement
        // would admit it by construction.
        //
        // The three link types are deliberately absent: they are a *feed* event, the same kind of
        // cross-game effect a check is, and they are asserted as public in the test below.
        // `goal` moved out of this list, for the reason given on PUBLIC_KINDS. `admin` stays in it:
        // an explicitly-run release leaves one, and it is withheld along with every other verb.
        let private = [
            "chat",
            "admin",
            "cheat",
            "hints",
            "connected",
            "disconnected",
            "tags_changed",
            "started",
            "stopped",
            "option_changed",
            "slot_password_changed",
            "options",
        ];
        let lines: Vec<String> = private.iter().map(|k| line(k)).collect();

        let frame = batch(
            "replay",
            &journal::Replay::of(lines),
            1,
            None,
            Visibility::Feed,
        );
        for kind in private {
            assert!(
                !frame.contains(kind),
                "a viewer at the feed tier was sent a `{kind}` record"
            );
        }
        assert!(
            !frame.contains("the quiet part"),
            "chat text reached the wire for a viewer who may not read it"
        );

        // Withheld, not hidden: an incomplete history must say that it is incomplete.
        let parsed: serde_json::Value = serde_json::from_str(&frame).expect("valid JSON");
        assert_eq!(parsed["withheld"], private.len());
        assert!(parsed["events"].as_array().expect("events").is_empty());
    }

    /// The chat tier is the feed tier plus three kinds and nothing else. The bulk narrowing still
    /// applies: who ordered a release is no more a participant's business than the audience's.
    #[test]
    fn the_chat_tier_adds_chat_and_presence_and_nothing_else() {
        let frame_for = |lines: Vec<String>| -> serde_json::Value {
            serde_json::from_str(&batch(
                "replay",
                &journal::Replay::of(lines),
                1,
                None,
                Visibility::Chat,
            ))
            .expect("valid JSON")
        };

        let shown: Vec<String> = PUBLIC_KINDS
            .iter()
            .chain(CHAT_KINDS.iter())
            .map(|k| line(k))
            .collect();
        let count = shown.len();
        let frame = frame_for(shown);
        assert_eq!(frame["events"].as_array().expect("events").len(), count);
        assert!(frame.get("withheld").is_none());

        let hidden: Vec<String> = [
            "admin",
            "cheat",
            "hints",
            "tags_changed",
            "started",
            "stopped",
            "option_changed",
            "slot_password_changed",
            "options",
            "something_pahoa_added_later",
        ]
        .iter()
        .map(|k| line(k))
        .chain([r#"{"at":1.0}"#.to_string(), "not json".to_string()])
        .collect();
        let count = hidden.len();
        let frame = frame_for(hidden);
        assert!(frame["events"].as_array().expect("events").is_empty());
        assert_eq!(frame["withheld"], count);

        let frame = frame_for(vec![bulk("release")]);
        assert!(frame["events"][0].get("trigger").is_none());

        // A server announcement is chat with nobody's slot on it. The null is what tells it from a
        // player whose alias is `[Server]`.
        let frame = frame_for(vec![
            r#"{"type":"chat","at":1.0,"team":null,"slot":null,"text":"[Server]: hi"}"#.to_string(),
        ]);
        assert_eq!(frame["events"][0]["text"], "[Server]: hi");
        assert!(frame["events"][0]["slot"].is_null());
    }

    /// Ownership alone is not enough, and neither staff gate can be walked around from here.
    #[tokio::test]
    async fn a_slot_speaks_only_for_its_holder_and_only_while_staff_allow_it() {
        crate::testdb::with_db(|pool| async move {
            let mut conn = pool.get().await.expect("connection");
            let generation = crate::testdb::insert_generation(&mut conn).await;
            let room =
                crate::testdb::insert_room(&mut conn, generation, "running", "per_slot").await;
            crate::testdb::insert_slot(&mut conn, room, 1, Some("secret")).await;
            let mut slot = slot::get(&mut conn, room, 1)
                .await
                .expect("get")
                .expect("slot 1");
            let mine = 100;
            slot.owner_id = Some(mine);

            use room::SlotAuth::{None as Open, PerSlot};
            assert_eq!(chat_refusal(mine, &slot, PerSlot, "hi"), None);
            assert_eq!(chat_refusal(mine, &slot, PerSlot, "!release"), None);
            assert!(chat_refusal(mine + 1, &slot, PerSlot, "hi").is_some());

            slot.password_hidden = true;
            assert_eq!(chat_refusal(mine, &slot, PerSlot, "hi"), None);
            assert!(chat_refusal(mine, &slot, PerSlot, "!release").is_some());
            // A flag left over from another mode withholds nothing.
            assert_eq!(chat_refusal(mine, &slot, Open, "!release"), None);

            slot.locked_at = Some(chrono::Utc::now());
            assert!(chat_refusal(mine, &slot, Open, "hi").is_some());

            slot.locked_at = None;
            slot.owner_id = None;
            assert!(chat_refusal(mine, &slot, Open, "hi").is_some());
        })
        .await;
    }

    /// A slot is offered its own game's items, and of its locations only those its world has.
    #[tokio::test]
    async fn hints_are_suggested_from_the_slots_own_game_and_world() {
        use puna_core::artifact::names::{GameNames, NameTables};

        crate::testdb::with_db(|pool| async move {
            let mut conn = pool.get().await.expect("connection");
            let generation = crate::testdb::insert_generation(&mut conn).await;
            let room = crate::testdb::insert_room(&mut conn, generation, "running", "none").await;
            for n in [1, 2] {
                crate::testdb::insert_slot(&mut conn, room, n, None).await;
            }

            let table = |names: &[(i64, &str)]| {
                names
                    .iter()
                    .map(|(id, name)| (*id, name.to_string()))
                    .collect()
            };
            let tables = NameTables {
                games: [
                    (
                        "A Link to the Past".to_string(),
                        GameNames {
                            items: table(&[(1, "Progressive Sword"), (2, "Sword Beam")]),
                            locations: table(&[(10, "Attic Chest"), (11, "Cellar Chest")]),
                        },
                    ),
                    (
                        "Another".to_string(),
                        GameNames {
                            items: table(&[(1, "Other Sword")]),
                            locations: table(&[(10, "Other Chest")]),
                        },
                    ),
                ]
                .into(),
                slot_locations: [(1, vec![11])].into(),
                datapackage_bytes: 1,
            };
            puna_core::model::names::store(&mut conn, generation, &tables)
                .await
                .expect("store");

            let cache = NameCache::default();
            let one = slot::get(&mut conn, room, 1)
                .await
                .expect("get")
                .expect("1");
            let two = slot::get(&mut conn, room, 2)
                .await
                .expect("get")
                .expect("2");

            let items = hintable(&mut conn, &cache, generation, &one, "item", "sword")
                .await
                .expect("items");
            // The name that starts that way first, and the one a native datalist would not find.
            assert_eq!(
                items,
                Some(vec!["Sword Beam".into(), "Progressive Sword".into()])
            );

            let locations = hintable(&mut conn, &cache, generation, &one, "location", "chest")
                .await
                .expect("locations");
            assert_eq!(locations, Some(vec!["Cellar Chest".into()]));

            // No list for this slot: the game's table rather than nothing.
            let fallback = hintable(&mut conn, &cache, generation, &two, "location", "chest")
                .await
                .expect("locations");
            assert_eq!(fallback.expect("a list").len(), 2);

            assert_eq!(
                hintable(&mut conn, &cache, generation, &one, "player", "x")
                    .await
                    .expect("refused"),
                None
            );
        })
        .await;
    }

    /// A failure's own text can name the room's address, so it is not repeated to the sender. What
    /// the room said, and that it is not running, are.
    #[test]
    fn a_failed_line_never_repeats_the_transport_error() {
        let row =
            |state: &str, result: Option<command::CommandOutput>, error: Option<&str>| CommandRow {
                id: puna_core::ids::CommandId::new(),
                room_id: puna_core::ids::RoomId::new(),
                requested_by: 100,
                requested_role: None,
                command: command::RoomCommand::Chat {
                    slot: 1,
                    text: "hi".into(),
                },
                state: state.into(),
                result,
                error: error.map(str::to_string),
                requested_at: chrono::Utc::now(),
                finished_at: None,
            };

        let failed = chat_answer(&row(
            "failed",
            None,
            Some("could not resolve mw-abc.ns.svc"),
        ));
        assert!(!failed.0.to_string().contains("mw-abc"));
        assert_eq!(failed.0["ok"], false);
        assert_eq!(failed.0["uncertain"], true);

        // Read off the errors themselves: a reworded one would turn a certain "no" into a maybe.
        use puna_core::room::RoomError;
        for (error, certain) in [
            (RoomError::Status { status: 400 }, true),
            (
                RoomError::Refused {
                    status: 400,
                    detail: "unknown command".into(),
                },
                true,
            ),
            (RoomError::RateLimited { retry_after: None }, true),
            (RoomError::Status { status: 503 }, false),
        ] {
            let answer = chat_answer(&row("failed", None, Some(&error.to_string())));
            assert_eq!(answer.0.get("uncertain").is_none(), certain, "{error}");
        }

        // Only the sender's own line, in this room, and never a staff command.
        let mut mine = row("pending", None, None);
        assert!(is_line_of(&mine, mine.room_id, 100));
        assert!(!is_line_of(&mine, mine.room_id, 101));
        assert!(!is_line_of(&mine, puna_core::ids::RoomId::new(), 100));
        mine.command = command::RoomCommand::Status;
        assert!(!is_line_of(&mine, mine.room_id, 100));

        let rejected = chat_answer(&row("rejected", None, Some("this room is not running")));
        assert_eq!(rejected.0["lines"][0], "this room is not running");

        let spoken = chat_answer(&row(
            "ok",
            Some(command::CommandOutput {
                ok: true,
                ..Default::default()
            }),
            None,
        ));
        assert_eq!(spoken.0["ok"], true);
        assert!(spoken.0["lines"].as_array().expect("lines").is_empty());

        let refused = chat_answer(&row("ok", Some(Default::default()), None));
        assert_eq!(refused.0["ok"], false);
        assert_eq!(refused.0["lines"].as_array().expect("lines").len(), 1);
    }

    fn bulk(kind: &str) -> String {
        format!(
            r#"{{"type":"{kind}","at":1.0,"team":0,"slot":1,"player":"Troy","trigger":"admin","items":131}}"#
        )
    }

    /// **A bulk release or collect reaches a public viewer, and its `trigger` does not.**
    ///
    /// The record exists at all because pahoa added it at Puna's request: before that the
    /// announcement was broadcast and never written down, so a world emptied with nothing above it
    /// saying why. Publishing the line is the whole point, so it is asserted rather than assumed.
    ///
    /// `trigger` is the deliberate exception, and it is a decision against pahoa's own
    /// recommendation. See `PUBLIC_BULK_FIELDS`. Everything else on the record is what lets the
    /// line read: who, and how many.
    #[test]
    fn a_release_reaches_a_public_viewer_without_saying_who_ordered_it() {
        for kind in ["release", "collect"] {
            let frame = batch(
                "replay",
                &journal::Replay::of(vec![bulk(kind)]),
                1,
                None,
                Visibility::Feed,
            );
            let parsed: serde_json::Value = serde_json::from_str(&frame).expect("valid JSON");
            let events = parsed["events"].as_array().expect("events");

            assert_eq!(events.len(), 1, "a `{kind}` was withheld from the feed");
            assert!(parsed.get("withheld").is_none());
            assert!(
                !frame.contains("trigger") && !frame.contains("admin"),
                "a feed viewer was told what set off a `{kind}`"
            );
            // The line still has to be renderable, or withholding one field has cost the record.
            assert_eq!(events[0]["player"], "Troy");
            assert_eq!(events[0]["items"], 131);
        }
    }

    /// An organizer keeps `trigger`, which is the half that makes this a tier decision rather than
    /// a blanket removal. Discriminating costs one parameter, so the narrowing applies exactly
    /// where the argument for it applies.
    #[test]
    fn an_organizer_is_told_what_set_off_a_release() {
        let frame = batch(
            "replay",
            &journal::Replay::of(vec![bulk("release")]),
            1,
            None,
            Visibility::Everything,
        );
        let parsed: serde_json::Value = serde_json::from_str(&frame).expect("valid JSON");
        assert_eq!(parsed["events"][0]["trigger"], "admin");
    }

    /// **The narrowing is an allowlist, so a field pahoa adds later is withheld by default.**
    ///
    /// A blocklist naming `trigger` would pass through whatever arrives next (an operator's
    /// reason, a note, anything), and it would do it silently, on the tier that is meant to be
    /// shareable with an audience the organizers did not choose. The cost of the allowlist is a
    /// useful new field going unseen until somebody adds it, which is a change that gets noticed.
    #[test]
    fn a_field_this_build_does_not_know_never_reaches_a_public_viewer() {
        // One line, because a record is one line: `Replay::of` splits on newlines exactly as the
        // file walk does, so a fixture wrapped for the margin would be two halves of a record and
        // neither would parse.
        let record = r#"{"type":"release","at":1.0,"slot":1,"player":"Troy","items":3,"reason":"griefing, see #mod-log","ordered_by":"an organizer"}"#;
        let frame = batch(
            "replay",
            &journal::Replay::of(vec![record.to_string()]),
            1,
            None,
            Visibility::Feed,
        );

        assert!(
            !frame.contains("griefing"),
            "an operator's note reached the public feed"
        );
        assert!(!frame.contains("ordered_by"));
        assert!(
            frame.contains("Troy"),
            "and the record itself was lost with it"
        );

        // The organizer's view is untouched: this narrows what is rendered, it does not decide
        // what is fit to exist.
        let frame = batch(
            "replay",
            &journal::Replay::of(vec![record.to_string()]),
            1,
            None,
            Visibility::Everything,
        );
        assert!(frame.contains("griefing"));
    }

    /// A goal is public, and it is the line that explains the flood underneath it.
    #[test]
    fn a_goal_reaches_a_public_viewer() {
        let frame = batch(
            "replay",
            &journal::Replay::of(vec![line("goal")]),
            1,
            None,
            Visibility::Feed,
        );
        let parsed: serde_json::Value = serde_json::from_str(&frame).expect("valid JSON");
        assert_eq!(parsed["events"].as_array().expect("events").len(), 1);
        assert!(parsed.get("withheld").is_none());
    }

    /// The feed itself, the screenshot: `check`, the two link conventions it carries, and `gap`.
    ///
    /// **The links belong here for the same reason a check does**: a discrete cross-game effect
    /// landing on somebody. DeathLink was only ever the popular convention rather than the only
    /// one, so admitting it and withholding TrapLink would be an editorial guess rather than a
    /// property of the protocol, and *"why did I get a trap I never earned"* is precisely what a
    /// reader opens a feed to answer.
    ///
    /// **RingLink is asserted as WITHHELD in the same test**, deliberately in the same place the
    /// other two are admitted, because that is the contrast somebody will come here to check. It is
    /// not an editorial judgment about conventions: it fires on a counter changing rather than on a
    /// discrete event, pahoa stopped journaling it on frequency grounds, and this build has no
    /// renderer for it, so it reaches a feed viewer only as a raw object nobody can read. Out of
    /// `PUBLIC_KINDS`, it degrades to exactly what any unrecognized kind does.
    ///
    /// **Every event goes out with the offset its own record begins at, withheld ones and all.**
    ///
    /// The page anchors its backwards walk on the offset of whatever row is at the top, so this is
    /// the number a `before` request is eventually built from. Two ways to get it wrong and neither
    /// shows up as an error anywhere:
    ///
    /// * An offset that is off by any amount is a `before` that is not a record boundary. The
    ///   server drops the partial first line it finds there, so the page ends up skipping a record
    ///   or serving one twice, a screenful away from the frame that carried the bad number.
    /// * **A withheld record must take its offset with it.** The array travels beside `events`, not
    ///   beside the file's lines, so a viewer at the feed tier, who is by definition having records
    ///   filtered out, would otherwise get offsets shifted by however many were withheld. That is
    ///   the public tier, the one this page exists to be shareable on.
    #[test]
    fn every_event_carries_the_offset_of_its_own_record() {
        let lines = vec![line("check"), line("chat"), line("check")];
        let replay = journal::Replay::of(lines);
        let offsets = replay.offsets.clone();
        assert_eq!(offsets.len(), 3, "the fixture lost a line");

        let everything: serde_json::Value =
            serde_json::from_str(&batch("replay", &replay, 1, None, Visibility::Everything))
                .expect("valid JSON");
        assert_eq!(
            everything["starts"],
            serde_json::json!(offsets),
            "an organizer's frame does not carry each record's own offset"
        );
        assert_eq!(
            everything["start"], 0,
            "the frame's own boundary is missing"
        );

        // The feed tier withholds the chat line, so the offsets that travel are the first and the
        // THIRD: skipping the withheld one, never renumbering around it.
        let feed: serde_json::Value =
            serde_json::from_str(&batch("replay", &replay, 1, None, Visibility::Feed))
                .expect("valid JSON");
        assert_eq!(feed["events"].as_array().expect("events").len(), 2);
        assert_eq!(
            feed["starts"],
            serde_json::json!([offsets[0], offsets[2]]),
            "a withheld record shifted the offsets of the records around it"
        );
    }

    /// `gap` rides with the links because it is the only evidence the history has holes.
    #[test]
    fn the_feed_carries_checks_links_and_the_gap_marker() {
        let lines = vec![
            line("check"),
            line("deathlink"),
            line("traplink"),
            r#"{"type":"gap","dropped":7}"#.to_string(),
        ];
        let parsed: serde_json::Value = serde_json::from_str(&batch(
            "append",
            &journal::Replay::of(lines),
            9,
            None,
            Visibility::Feed,
        ))
        .expect("valid JSON");

        let events = parsed["events"].as_array().expect("events");
        assert_eq!(events.len(), 4, "the feed dropped a record it should carry");
        assert_eq!(events[3]["dropped"], 7);
        assert!(parsed.get("withheld").is_none());

        // The third convention, which this build renders nothing for. Counted rather than dropped,
        // like anything else it does not know.
        let rings: serde_json::Value = serde_json::from_str(&batch(
            "append",
            &journal::Replay::of(vec![line("ringlink")]),
            9,
            None,
            Visibility::Feed,
        ))
        .expect("valid JSON");
        assert!(
            rings["events"].as_array().expect("events").is_empty(),
            "a ring link reaches a feed viewer, who has no renderer for it and would see a raw \
             object in a column of sentences"
        );
        assert_eq!(rings["withheld"], 1);
    }

    /// **An unknown type fails CLOSED on the public feed.**
    ///
    /// The opposite of the organizer rule below, deliberately: a record type this build has never
    /// seen could be anything, so defaulting to "show it" would mean the next thing pahoa journals
    /// is disclosed by a Puna that predates it and knows nothing about it.
    #[test]
    fn an_unknown_record_is_withheld_from_the_feed_and_kept_for_an_organizer() {
        let lines = vec![line("something_pahoa_added_later")];

        let public: serde_json::Value = serde_json::from_str(&batch(
            "append",
            &journal::Replay::of(lines.clone()),
            1,
            None,
            Visibility::Feed,
        ))
        .expect("valid JSON");
        assert!(public["events"].as_array().expect("events").is_empty());
        assert_eq!(public["withheld"], 1);

        let staff: serde_json::Value = serde_json::from_str(&batch(
            "append",
            &journal::Replay::of(lines.clone()),
            1,
            None,
            Visibility::Everything,
        ))
        .expect("valid JSON");
        assert_eq!(staff["events"][0]["type"], "something_pahoa_added_later");
        assert!(staff.get("withheld").is_none());
    }

    /// A torn line reaches an organizer as itself. Dropping it would present an incomplete history
    /// as a complete one, which is what pahoa's `gap` record exists to prevent.
    #[test]
    fn a_line_that_will_not_parse_is_carried_through_to_an_organizer() {
        let lines = vec![r#"{"type":"check","at":2.0,"fin"#.to_string()];
        let frame: serde_json::Value = serde_json::from_str(&batch(
            "replay",
            &journal::Replay::of(lines.clone()),
            42,
            Some(99),
            Visibility::Everything,
        ))
        .expect("valid JSON");

        assert_eq!(frame["events"][0]["type"], "unreadable");
        assert_eq!(frame["events"][0]["raw"], lines[0]);
        assert_eq!(frame["cursor"], 42);
        assert_eq!(frame["size"], 99);
    }

    /// An append frame carries no size: the page uses it for the download hint, and a value that
    /// changed under it every second would be noise rather than information.
    #[test]
    fn only_the_opening_frame_reports_the_file_size() {
        let frame: serde_json::Value = serde_json::from_str(&batch(
            "append",
            &journal::Replay::default(),
            7,
            None,
            Visibility::Feed,
        ))
        .expect("valid JSON");
        assert_eq!(frame["kind"], "append");
        assert!(frame.get("size").is_none());
    }

    /// An organizer reads the whole file whatever the room says, and nobody else does.
    ///
    /// The download route is what this guards, and its refusal is additionally pinned by a source
    /// lint in `tests/templates.rs`: a mutation removing the check from the route left every test
    /// here green, which is the same gap `a_restart_would_land` had.
    ///
    /// **A helper is not an organizer here**, which is the one place this tier disagrees with M20's
    /// "a helper runs the multiworld": running it does not include reading everything anybody said
    /// in it, and a helper on a `disabled` room is refused like any other viewer.
    #[test]
    fn an_organizer_reads_everything_and_the_room_decides_for_everybody_else() {
        use room::JournalPolicy as P;

        for policy in [P::Disabled, P::Feed, P::Chat, P::Full] {
            assert_eq!(
                visibility_for(Some(RoomRole::Organizer), false, policy),
                Some(Visibility::Everything),
                "an organizer is bound by {}; the policy names the tier BELOW them",
                policy.as_sql()
            );
        }

        // Everybody else, including a helper, takes the room's answer.
        for role in [Some(RoomRole::Helper), None] {
            for owns in [true, false] {
                let seen = |policy| visibility_for(role, owns, policy);
                assert_eq!(seen(P::Disabled), None);
                assert_eq!(seen(P::Feed), Some(Visibility::Feed));
                assert_eq!(seen(P::Full), Some(Visibility::Everything));
                // The one policy that asks whether the viewer is a participant.
                let expected = if role.is_some() || owns {
                    Visibility::Chat
                } else {
                    Visibility::Feed
                };
                assert_eq!(seen(P::Chat), Some(expected));
            }
        }
    }

    /// **A refused viewer gets nothing, never a quieter feed.**
    ///
    /// Its own test because the failure is silent in the direction that matters: `visibility_for`
    /// returning `Some(Feed)` instead of `None` leaves every caller working, the page still
    /// renders, the socket still streams, and the setting an organizer just chose does nothing at
    /// all. Nothing else in the suite would notice, because `Feed` is a legitimate answer
    /// everywhere it appears.
    #[test]
    fn a_disabled_journal_refuses_rather_than_narrowing() {
        assert_eq!(
            visibility_for(None, true, room::JournalPolicy::Disabled),
            None,
            "a disabled journal must refuse; a narrower feed is not a refusal"
        );
        assert_eq!(
            visibility_for(Some(RoomRole::Helper), true, room::JournalPolicy::Disabled),
            None
        );
    }

    /// Render the feed page for one viewer.
    ///
    /// Everything that depends on `Visibility` is derived from the one argument, as it is in the
    /// handler, which is what stops a test proving a property of a combination the route cannot
    /// produce.
    fn page_html(room: &room::Room, everything: bool, my_slots: &str) -> String {
        let visibility = if everything {
            Visibility::Everything
        } else {
            Visibility::Feed
        };
        page_at(room, visibility, my_slots, &[])
    }

    fn page_at(
        room: &room::Room,
        visibility: Visibility,
        my_slots: &str,
        speaks_as: &[(i32, &str)],
    ) -> String {
        use askama::Template;

        JournalTemplate {
            base: crate::tpl::TplContext::new(&Session::default()),
            room: room.clone(),
            size: Some(1024 * 1024),
            may_download: visibility == Visibility::Everything,
            sees_more_than_gameplay: visibility != Visibility::Feed,
            scope: visibility.scope(),
            gameplay_kinds: PUBLIC_KINDS.join(" "),
            my_slots: my_slots.into(),
            chat_slots: speaks_as
                .iter()
                .map(|(slot_number, name)| slot::OwnedSlot {
                    slot_number: *slot_number,
                    player_name: name.to_string(),
                })
                .collect(),
            max_chat: command::MAX_CHAT_CHARS,
        }
        .render()
        .expect("renders")
    }

    /// One slot is a name, several are a choice, none is no input at all.
    ///
    /// The page's oldest rule is asserted over the fullest version of it: the form posts to the
    /// feed's id, never the room's.
    #[test]
    fn the_chat_input_offers_exactly_the_slots_a_viewer_holds() {
        let room = crate::routes::rooms::tests::a_room();

        let none = page_at(&room, Visibility::Chat, "", &[]);
        assert!(!none.contains("journal-chat"));
        assert!(!none.contains("/static/chat.js"));
        // Chat is more than gameplay, so this viewer has something for that filter to hide.
        assert!(none.contains("journal-filter-gameplay"));
        assert!(!none.contains("/download"));
        assert!(none.contains(r#"data-scope="gameplay and chat""#));

        let one = page_at(&room, Visibility::Chat, "3", &[(3, "Lemur <b>")]);
        assert!(one.contains(r#"<input type="hidden" name="slot" value="3">"#));
        assert!(!one.contains(r#"<select name="slot""#));
        assert!(one.contains("Lemur") && !one.contains("<b>"), "unescaped");

        let many = page_at(
            &room,
            Visibility::Chat,
            "3 11",
            &[(3, "Lemur"), (11, "Moss")],
        );
        assert!(many.contains(r#"<select name="slot""#));
        assert!(many.contains(r#"<option value="3">Lemur</option>"#));
        assert!(many.contains(r#"<option value="11">Moss</option>"#));
        assert!(many.contains(&format!(r#"action="/journal/{}/chat""#, room.journal_id)));
        assert!(many.contains(&format!(
            r#"data-slots="/journal/{}/slot/""#,
            room.journal_id
        )));
        assert!(!many.contains(&room.id.to_string()));
        assert!(many.contains(r#"id="journal-chat""#));
    }

    /// **The page offers the file exactly where the socket is not filtering.**
    ///
    /// The route refuses regardless, so this is about not offering a link that would 404, but it
    /// is also the page saying, in words, what is in the file. A viewer who cannot have it should
    /// not be left wondering whether it is missing.
    ///
    /// The flag it renders is `visibility == Everything`, so it tracks the room's policy without
    /// the template ever seeing one: `may_download` is decided in the handler, which is the same
    /// rule `SlotView` follows and for the same reason: a template cannot prove it withheld
    /// something.
    #[test]
    fn the_file_is_offered_only_where_nothing_is_being_withheld() {
        let room = crate::routes::rooms::tests::a_room();
        let render = |everything| page_html(&room, everything, "");

        let staff = render(true);
        assert!(
            staff.contains("/download"),
            "a viewer entitled to the whole history is not offered the file"
        );
        assert!(
            staff.contains("chat"),
            "the page does not say what is in the file it is handing over"
        );

        let viewer = render(false);
        assert!(
            !viewer.contains("/download"),
            "a filtered viewer is offered a download carrying exactly what was filtered"
        );
        // The feed itself is still there: that is the whole point of the tier split.
        assert!(viewer.contains("journal-status"));
    }

    /// **A view filter is offered only where it would do something.**
    ///
    /// The three boxes are decided here rather than in markup for the reason every control on
    /// these pages is, and each has a different condition:
    ///
    ///   * **gameplay only** narrows what the *socket* already sends, so for a viewer at the `feed`
    ///     tier it can hide nothing at all. Offering it there would be a control implying a choice
    ///     they do not have, over a feed that is already narrowed, and it would read as broken.
    ///   * **my slots** needs slots. For a spectator, an anonymous viewer, or a staff member who
    ///     plays nothing in this room, it would hide the entire feed on the first click.
    ///   * **hide filler** asks nothing of the viewer and is always offered.
    ///
    /// Rendering rather than reading, because the gate is a template condition and a template
    /// condition is what a mistake here would be.
    #[test]
    fn a_view_filter_is_offered_only_to_somebody_it_can_do_something_for() {
        let room = crate::routes::rooms::tests::a_room();

        let staff = page_html(&room, true, "3 11");
        assert!(
            staff.contains("journal-filter-gameplay"),
            "a viewer sent everything is not offered the gameplay filter, which is the only one \
             they could possibly want"
        );
        assert!(staff.contains("journal-filter-personal"));

        let public = page_html(&room, false, "");
        assert!(
            !public.contains("journal-filter-gameplay"),
            "a viewer the socket already filters is offered a box that hides nothing, which reads \
             as a broken control rather than as a narrowed feed"
        );
        assert!(
            !public.contains("journal-filter-personal"),
            "somebody holding no slot here is offered a personal filter, which hides every line on \
             the page the moment it is ticked"
        );

        // The one that asks nothing of the viewer, and therefore the one every viewer gets.
        for html in [&staff, &public] {
            assert!(
                html.contains("journal-filter-filler"),
                "the filler filter depends on nothing about the viewer and must always be offered"
            );
        }

        // A viewer at the feed tier still gets the kind list: it is what the gameplay filter would
        // key on, it is a constant rather than anything about them, and withholding it would make
        // the attribute mean two things depending on who is reading.
        assert!(
            public.contains("data-gameplay-kinds="),
            "the page no longer carries the gameplay set, so the filter has nothing to match on"
        );
    }

    /// **A feed link hands over the feed and not the room.**
    ///
    /// The page is addressed by `journal_id`, which is derivable from neither the room's id nor its
    /// tracker's, so this asserts what the markup must not carry. It is the same property M8b
    /// asserts for the tracker, and it is asserted by rendering rather than by reading, because the
    /// leak that matters is whatever reaches the browser: an `href` back to the room, a `data-`
    /// attribute the script reads, a download URL with the id in its path.
    ///
    /// The room's **name** is deliberately present. It tells a viewer which feed they are watching,
    /// it is already on the public room page, and it names nothing that can be navigated to.
    #[test]
    fn the_feed_page_never_names_the_room_it_belongs_to() {
        let room = crate::routes::rooms::tests::a_room();
        let (id, tracker) = (room.id.to_string(), room.tracker_id.to_string());
        let journal = room.journal_id.to_string();

        for everything in [true, false] {
            // With slots, because that is the shape carrying the most into the markup: a viewer's
            // own slot numbers, which must still name nothing about the room.
            let html = page_html(&room, everything, "3 11");

            assert!(
                !html.contains(&id),
                "the feed page carries the room's id, so sharing the feed shares the room"
            );
            assert!(
                !html.contains("/room/"),
                "the feed page links back to the room it belongs to"
            );
            assert!(
                !html.contains(&tracker),
                "the feed page carries the tracker id, collapsing two separate capabilities"
            );
            // What it must carry: its own id, or nothing on the page can reach the feed.
            assert!(
                html.contains(&journal),
                "the feed page does not carry its own id"
            );
        }
    }

    /// **The saved file does not name the room either.**
    ///
    /// A `Content-Disposition` is the one part of a download that outlives the page and gets
    /// forwarded, so putting `room.id` in it would have handed the room over through the artifact
    /// after the URL had been carefully arranged not to. The room's *name* is deliberately kept: it
    /// is what tells three files apart in a downloads folder, and it names nothing navigable.
    #[test]
    fn the_saved_file_is_named_for_the_room_and_never_addresses_it() {
        let mut room = crate::routes::rooms::tests::a_room();
        room.name = "Friday Async".into();
        let name = download_name(&room);
        assert_eq!(name, "Friday-Async-feed.jsonl");
        assert!(!name.contains(&room.id.to_string()));
        assert!(!name.contains(&room.journal_id.to_string()));

        // The stem is an allowlist with no `.` at all, so `..` and a leading dot are unspellable
        // rather than filtered: the same rule the patch download follows, and for the same reason:
        // this is untrusted text out of a room name heading for a response header.
        room.name = "../../etc/passwd".into();
        let escaped = download_name(&room);
        assert!(!escaped.contains(".."), "{escaped}");
        assert!(!escaped.contains('/'), "{escaped}");
        assert!(escaped.ends_with("-feed.jsonl"), "{escaped}");

        // A room named entirely in punctuation still produces a filename.
        room.name = "!!!".into();
        assert_eq!(download_name(&room), "feed.jsonl");
    }

    #[test]
    fn a_request_degrades_to_the_default_rather_than_failing() {
        let parsed: FeedRequest = serde_json::from_str("{}").expect("empty object");
        assert!(parsed.from.is_none());
        let anchored: FeedRequest =
            serde_json::from_str(r#"{"from":{"at":1787729723.5}}"#).expect("an anchor");
        assert_eq!(anchored.from.unwrap().at, Some(1787729723.5));
        let lines: FeedRequest = serde_json::from_str(r#"{"from":{"lines":50}}"#).expect("lines");
        assert_eq!(lines.from.unwrap().lines, Some(50));

        // What a reconnect sends. The page has this offset already; the wire has to carry it.
        let after: FeedRequest = serde_json::from_str(r#"{"from":{"after":4096}}"#).expect("after");
        assert_eq!(after.from.unwrap().after, Some(4096));

        // A backfill, with and without a size. **`lines` sits beside `before`, not inside `from`**:
        // it bounds the page walking backwards, where `from.lines` bounds the opening tail, and the
        // two are asked for by different requests at different moments.
        let page: FeedRequest =
            serde_json::from_str(r#"{"before":8192,"lines":500}"#).expect("a sized backfill");
        assert_eq!((page.before, page.lines), (Some(8192), Some(500)));
        let whole: FeedRequest = serde_json::from_str(r#"{"before":8192}"#).expect("a backfill");
        assert_eq!((whole.before, whole.lines), (Some(8192), None));
    }

    /// **A backfill page never comes back empty because somebody asked for nothing.**
    ///
    /// An empty page reports `start: 0`, which is how the client learns it has reached the
    /// beginning of the file and stops walking. So a zero-sized request would answer a viewer in
    /// the middle of a 250 MB history with the one thing that means "there is no more", and the
    /// walk would stop somewhere arbitrary with nothing saying why: indistinguishable, on the page,
    /// from a room that simply has no more history.
    ///
    /// Through [`backfill_size`], which is the function the socket loop calls: reproducing the
    /// clamp here would be a test of a rule with its call site unpinned, which is a shape this
    /// project has shipped before.
    #[test]
    fn a_backfill_asking_for_nothing_is_not_answered_with_the_end_of_the_file() {
        let lines: Vec<String> = (0..8)
            .map(|n| format!(r#"{{"type":"check","at":{n}.0}}"#))
            .collect();
        let (_dir, path) = journal_file(&lines);
        let end = std::fs::metadata(&path).expect("the journal").len();

        assert_eq!(backfill_size(None), journal::MAX_REPLAY_LINES);
        assert_eq!(backfill_size(Some(50_000)), journal::MAX_REPLAY_LINES);
        let page = journal::before(&path, end, backfill_size(Some(0))).expect("a backfill page");
        assert_eq!(page.lines.len(), 1, "a zero-sized ask served no records");
        assert!(
            page.start > 0,
            "the page reported the start of the file, which stops the client's walk"
        );
    }

    /// Write `lines` to a journal and hand back the directory holding it.
    fn journal_file(lines: &[String]) -> (tempfile::TempDir, std::path::PathBuf) {
        use std::io::Write;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("history.jsonl");
        let mut file = std::fs::File::create(&path).expect("create");
        for line in lines {
            writeln!(file, "{line}").expect("write");
        }
        (dir, path)
    }

    fn anchor(after: Option<journal::Cursor>, lines: Option<usize>) -> Anchor {
        Anchor {
            lines,
            at: None,
            after,
        }
    }

    /// **The rollout bug, at the level it happens.**
    ///
    /// A reconnect used to ask for a tail, so a page that already showed the last hundred records
    /// got them again and rendered them twice. Confirmed happening on a re-rollout of the web tier,
    /// where it reads as a busy room rather than as a fault, which is why it survived.
    ///
    /// Resuming at the cursor returns **only what arrived while the socket was down**, and `start`
    /// equal to the offset asked for is what tells the page it may keep what it is showing.
    #[test]
    fn a_resume_returns_only_what_arrived_while_the_socket_was_down() {
        let mut lines: Vec<String> = (0..10).map(|n| line(&format!("check{n}"))).collect();
        let (_dir, path) = journal_file(&lines);

        // Where a follower would have been when the pod went away.
        let before = opening_replay(&path, &anchor(None, Some(100))).expect("tail");
        assert_eq!(before.lines.len(), 10);
        let cursor = before.cursor;

        // Three records land during the rollout.
        {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .expect("reopen");
            for n in 10..13 {
                lines.push(line(&format!("check{n}")));
                writeln!(file, "{}", lines[n]).expect("append");
            }
        }

        let resumed = opening_replay(&path, &anchor(Some(cursor), None)).expect("resume");
        assert_eq!(
            resumed.lines.len(),
            3,
            "a resume re-sent records the page already had"
        );
        assert_eq!(
            resumed.start, cursor,
            "start must equal the offset asked for, or the page throws its content away"
        );
    }

    /// Nothing happened while the socket was down: an empty frame that still joins.
    ///
    /// Worth its own case because it is the common one on a fast rollout, and because an empty
    /// replay must not read as a failed join: `start` still has to come back equal to the ask.
    #[test]
    fn a_resume_with_nothing_new_still_joins() {
        let lines: Vec<String> = (0..5).map(|n| line(&format!("check{n}"))).collect();
        let (_dir, path) = journal_file(&lines);

        let cursor = opening_replay(&path, &anchor(None, Some(100)))
            .expect("tail")
            .cursor;
        let resumed = opening_replay(&path, &anchor(Some(cursor), None)).expect("resume");

        assert!(resumed.lines.is_empty());
        assert_eq!(resumed.start, cursor);
    }

    /// **Both fallbacks report themselves the same way**, which is what lets the page carry one rule
    /// instead of two.
    ///
    /// A gap too large to send in one frame, and a file that was reset under the viewer, are
    /// different causes with the same correct answer: serve the latest records and let the page
    /// replace what it has. Appending either onto a page that kept its lines would leave a hole in
    /// the middle of the feed with nothing marking it.
    #[test]
    fn a_gap_too_large_and_a_reset_file_both_refuse_to_join() {
        // Too large: more than one frame may carry, asked for from the very beginning.
        let many: Vec<String> = (0..journal::MAX_REPLAY_LINES + 50)
            .map(|n| line(&format!("check{n}")))
            .collect();
        let (_dir, path) = journal_file(&many);

        let huge = opening_replay(&path, &anchor(Some(0), None)).expect("oversized resume");
        assert_eq!(
            huge.lines.len(),
            journal::DEFAULT_REPLAY_LINES,
            "an oversized resume serves a tail rather than everything"
        );
        assert_ne!(
            huge.start, 0,
            "and says so by reporting a start other than the offset asked for"
        );

        // Reset: the cursor is past the end of a file that is now shorter. `read_from` already
        // answers this with a tail; what is asserted here is that it is DISTINGUISHABLE.
        let short: Vec<String> = (0..3).map(|n| line(&format!("check{n}"))).collect();
        let (_dir2, short_path) = journal_file(&short);
        let stale = 900_000;
        let reset = opening_replay(&short_path, &anchor(Some(stale), None)).expect("reset");
        assert_eq!(reset.lines.len(), 3);
        assert_ne!(
            reset.start, stale,
            "a reset file must not look like a clean join"
        );
    }
}
