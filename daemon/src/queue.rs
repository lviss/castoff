//! The play queue: items queued after (or as) the currently playing one, and
//! the daemon's position within it -- see README's "Queueing (private
//! extension)" for the wire contract and `player.rs` for how `Player::play`
//! decides between playing an item immediately and only enqueueing it.
//!
//! Persisted as JSON so the queue survives a daemon restart (see
//! `default_state_path`); `Player::build` reloads it at startup, and every
//! mutation in `player.rs` is followed by a `save` call. A restart does not
//! resume playback on its own -- only the queue's contents and position are
//! remembered; mpv itself always starts fresh and idle, and nothing here
//! auto-plays until a client sends a command.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::fcast::{PlayMessage, QueueItemMessage, QueueStateMessage};
use crate::player::now_millis;

const STATE_FILE_NAME: &str = "queue.json";

/// One queued item: the exact `PlayMessage` it was enqueued with (so
/// replaying it -- auto-advance, a jump, or a reload after restart -- plays
/// it identically to how a fresh `Play` would have), plus whatever title and
/// length `player.rs`'s background metadata lookup has resolved for it, if
/// any (see `set_metadata`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct QueueEntry {
    message: PlayMessage,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    duration_secs: Option<f64>,
    /// A thumbnail URL for this entry, if one is available -- see
    /// `QueueItemMessage::thumbnail`'s doc comment for the two sources.
    /// Set at `push` time for an uploaded-image entry (resolved
    /// synchronously, no lookup needed) or later via `set_metadata` for a
    /// YouTube entry (resolved asynchronously, same as `title`).
    #[serde(default)]
    thumbnail: Option<String>,
    /// Stable identity for this entry, distinct from its (reusable) vector
    /// index -- see `Queue::push` and `set_metadata`.
    #[serde(default)]
    id: u64,
}

/// The play queue: every item ever queued, in queue order, plus the index of
/// the current one.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Queue {
    items: Vec<QueueEntry>,
    position: Option<usize>,
    /// Counter handed out (and bumped) by `push`, so each entry gets an id
    /// distinct from every other entry ever pushed, including ones a later
    /// `clear` removed. Needed because `clear` (unlike every prior queue
    /// mutation) can make a vector index vacant and then have a later `push`
    /// reuse it -- an in-flight `spawn_metadata_lookup` for the cleared
    /// entry must not mistake the new entry at that index for the old one it
    /// was resolving (see `set_metadata`).
    #[serde(default)]
    next_id: u64,
}

impl Queue {
    /// Append `item` to the queue and return its index and id. `thumbnail`
    /// is resolved synchronously by the caller -- e.g. `player.rs`'s `play`
    /// resolving an uploaded image's `file://` URL via
    /// `ImageStore::thumbnail_path_for_file_url` -- since that needs no
    /// lookup; `None` for anything else. Title/length (and, for a YouTube
    /// entry, its thumbnail too) start absent -- `player.rs`'s
    /// `spawn_metadata_lookup` fills those in later via `set_metadata`, if at
    /// all.
    pub fn push(&mut self, item: PlayMessage, thumbnail: Option<String>) -> (usize, u64) {
        let id = self.next_id;
        self.next_id += 1;
        self.items.push(QueueEntry {
            message: item,
            title: None,
            duration_secs: None,
            thumbnail,
            id,
        });
        (self.items.len() - 1, id)
    }

    /// Record the title/length/thumbnail resolved for the item at `index`,
    /// as long as it's still the same entry the lookup was launched for (see
    /// `player.rs`'s `spawn_metadata_lookup`). A no-op if `index` is out of
    /// range -- e.g. `clear` emptied the queue, or it was otherwise rebuilt
    /// shorter, while the lookup was still in flight -- or if `index` now
    /// holds a different entry than `id` identifies, e.g. a `clear` followed
    /// by a `push` that reused the same now-vacant index; it must not panic
    /// or overwrite an unrelated entry either way.
    pub fn set_metadata(
        &mut self,
        index: usize,
        id: u64,
        title: Option<String>,
        duration_secs: Option<f64>,
        thumbnail: Option<String>,
    ) {
        if let Some(entry) = self.items.get_mut(index) {
            if entry.id == id {
                entry.title = title;
                entry.duration_secs = duration_secs;
                entry.thumbnail = thumbnail;
            }
        }
    }

    pub fn set_position(&mut self, position: Option<usize>) {
        self.position = position;
    }

    /// The queue's current position, if any (`to_state_message`'s
    /// `current_index` is the wire-shape equivalent). `player.rs` reads this
    /// to capture a rollback point before moving the position, so a load
    /// that fails before ever playing can be reverted to it.
    pub fn position(&self) -> Option<usize> {
        self.position
    }

    /// Move to the item after the current one, if any, and return it. Leaves
    /// the position unchanged (and returns `None`) when nothing has played
    /// yet, the queue is empty, or the current item is already last --
    /// callers (an explicit jump, or auto-advance on end-of-file) both treat
    /// that as "nothing to do" rather than an error.
    pub fn jump_forward(&mut self) -> Option<&PlayMessage> {
        let next = self.position?.checked_add(1)?;
        if next >= self.items.len() {
            return None;
        }
        self.position = Some(next);
        self.items.get(next).map(|entry| &entry.message)
    }

    /// Move to the item before the current one, if any. Same "no-op past the
    /// edge" contract as `jump_forward`.
    pub fn jump_backward(&mut self) -> Option<&PlayMessage> {
        let prev = self.position?.checked_sub(1)?;
        self.position = Some(prev);
        self.items.get(prev).map(|entry| &entry.message)
    }

    /// Move directly to the item at `index` and return it. Same "no-op past
    /// the edge" contract as `jump_forward`/`jump_backward`: an out-of-range
    /// index (e.g. a sender tapping a stale queue list) leaves `position`
    /// unchanged and returns `None` rather than panicking or erroring.
    pub fn jump_to(&mut self, index: usize) -> Option<&PlayMessage> {
        if index >= self.items.len() {
            return None;
        }
        self.position = Some(index);
        self.items.get(index).map(|entry| &entry.message)
    }

    /// Empty the queue and forget the current position -- see
    /// `Player::queue_clear`. The first operation that actually removes
    /// items from the queue (see the module doc comment).
    pub fn clear(&mut self) {
        self.items.clear();
        self.position = None;
    }

    /// This queue's state as the wire shape sent to FCast senders (see
    /// `Opcode::QueueState`).
    pub fn to_state_message(&self) -> QueueStateMessage {
        QueueStateMessage {
            generation_time: now_millis(),
            items: self
                .items
                .iter()
                .map(|entry| QueueItemMessage {
                    url: entry.message.url.clone().unwrap_or_default(),
                    container: entry.message.container.clone(),
                    title: entry.title.clone(),
                    duration_secs: entry.duration_secs,
                    thumbnail: entry.thumbnail.clone(),
                })
                .collect(),
            current_index: self.position,
        }
    }

    /// Load the persisted queue from `path`, or start empty if there is
    /// nothing there yet (first run), `path` is `None` (no writable state
    /// directory could be resolved -- see `default_state_path`), the file
    /// can't be read, or its contents don't parse. A corrupt or foreign state
    /// file must never stop the daemon from starting, only cost it the
    /// remembered queue.
    pub fn load(path: Option<&Path>) -> Self {
        let Some(path) = path else {
            return Self::default();
        };
        match std::fs::read(path) {
            Ok(data) => serde_json::from_slice(&data).unwrap_or_else(|e| {
                warn!(
                    error = %e,
                    ?path,
                    "persisted queue state did not parse; starting with an empty queue"
                );
                Self::default()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                warn!(
                    error = %e,
                    ?path,
                    "could not read persisted queue state; starting with an empty queue"
                );
                Self::default()
            }
        }
    }

    /// Persist this queue to `path` via a write-then-rename, so a crash
    /// mid-write can never leave a half-written file the next startup would
    /// fail to parse. A no-op when `path` is `None` (see `load`); failures
    /// are logged, not propagated, since a queue that can't be saved should
    /// not stop playback.
    pub fn save(&self, path: Option<&Path>) {
        let Some(path) = path else { return };
        if let Err(e) = self.try_save(path) {
            warn!(error = %e, ?path, "failed to persist queue state");
        }
    }

    fn try_save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let data = serde_json::to_vec_pretty(self)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, &data)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

/// The daemon's state directory, resolved (first match wins):
/// 1. `CASTOFF_STATE_DIR` -- explicit override, matching this daemon's other
///    `CASTOFF_*` env knobs.
/// 2. `STATE_DIRECTORY` -- set automatically by systemd when the unit
///    declares `StateDirectory=` (see `nix/tv-box.nix`'s `cage-tty1`
///    service); may list several colon-separated directories, of which the
///    first is used.
/// 3. `XDG_STATE_HOME` (the XDG Base Directory spec's state-file location).
/// 4. `$HOME/.local/state/castoff` (XDG's own fallback for an unset
///    `XDG_STATE_HOME`).
///
/// `None` when none of these resolve (no `HOME` either). Shared by
/// `default_state_path` (the queue's own JSON file) and `images.rs`'s
/// `ImageStore::from_env`, so there is one state-directory knob for the
/// whole daemon, not one per subsystem.
pub fn default_state_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("CASTOFF_STATE_DIR") {
        return Some(PathBuf::from(dir));
    }
    if let Ok(dirs) = std::env::var("STATE_DIRECTORY") {
        if let Some(first) = dirs.split(':').find(|s| !s.is_empty()) {
            return Some(PathBuf::from(first));
        }
    }
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
        return Some(PathBuf::from(xdg).join("castoff"));
    }
    if let Ok(home) = std::env::var("HOME") {
        return Some(PathBuf::from(home).join(".local/state/castoff"));
    }
    None
}

/// Default queue persistence file: `queue.json` under [`default_state_dir`].
/// `None` when that resolves to nothing -- the queue then stays in-memory
/// only for that run; `Player::new` logs this once at startup rather than on
/// every save.
pub fn default_state_path() -> Option<PathBuf> {
    default_state_dir().map(|dir| dir.join(STATE_FILE_NAME))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(url: &str) -> PlayMessage {
        PlayMessage {
            url: Some(url.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn jump_forward_and_backward_move_within_bounds_only() {
        let mut queue = Queue::default();
        queue.push(item("a"), None);
        queue.push(item("b"), None);
        queue.push(item("c"), None);
        queue.set_position(Some(0));

        assert_eq!(
            queue.jump_forward().and_then(|i| i.url.clone()),
            Some("b".to_string())
        );
        assert_eq!(queue.position(), Some(1));
        assert_eq!(
            queue.jump_forward().and_then(|i| i.url.clone()),
            Some("c".to_string())
        );
        assert_eq!(queue.position(), Some(2));
        assert!(queue.jump_forward().is_none(), "no item after the last one");
        assert_eq!(
            queue.position(),
            Some(2),
            "position must not move past the end"
        );

        assert_eq!(
            queue.jump_backward().and_then(|i| i.url.clone()),
            Some("b".to_string())
        );
        assert_eq!(
            queue.jump_backward().and_then(|i| i.url.clone()),
            Some("a".to_string())
        );
        assert!(
            queue.jump_backward().is_none(),
            "no item before the first one"
        );
        assert_eq!(
            queue.position(),
            Some(0),
            "position must not move before the start"
        );
    }

    #[test]
    fn jump_to_moves_directly_to_a_valid_index() {
        let mut queue = Queue::default();
        queue.push(item("a"), None);
        queue.push(item("b"), None);
        queue.push(item("c"), None);
        queue.set_position(Some(0));

        assert_eq!(
            queue.jump_to(2).and_then(|i| i.url.clone()),
            Some("c".to_string())
        );
        assert_eq!(queue.position(), Some(2));
    }

    #[test]
    fn jump_to_an_out_of_range_index_is_a_no_op() {
        let mut queue = Queue::default();
        queue.push(item("a"), None);
        queue.set_position(Some(0));

        assert!(queue.jump_to(5).is_none());
        assert_eq!(
            queue.position(),
            Some(0),
            "position must not move for an out-of-range index"
        );
    }

    #[test]
    fn clear_empties_items_and_resets_position() {
        let mut queue = Queue::default();
        queue.push(item("a"), None);
        queue.push(item("b"), None);
        queue.set_position(Some(1));

        queue.clear();

        assert_eq!(queue.position(), None);
        assert!(queue.to_state_message().items.is_empty());
    }

    /// Regression test for the id-based staleness check in `set_metadata`:
    /// a `clear` followed by a `push` can reuse the same vector index for an
    /// unrelated entry (`clear` never used to be possible before this
    /// queue-clear feature, so index reuse could not happen previously). A
    /// metadata lookup launched for the first entry, at the index it held
    /// before the clear, must not overwrite the second, unrelated entry that
    /// now sits at that same index -- keyed off `id`, not `index`, exactly
    /// this scenario.
    #[test]
    fn set_metadata_after_clear_and_repush_does_not_overwrite_the_new_entry_at_the_reused_index()
    {
        let mut queue = Queue::default();
        let (old_index, old_id) = queue.push(item("a"), None);

        queue.clear();
        let (new_index, _new_id) = queue.push(item("b"), None);
        assert_eq!(
            new_index, old_index,
            "the cleared index must be reused by the next push for this regression to apply"
        );

        // The stale lookup for "a" resolves after "b" has taken its slot.
        queue.set_metadata(
            old_index,
            old_id,
            Some("wrong title".to_string()),
            Some(1.0),
            Some("https://wrong.invalid/thumb.jpg".to_string()),
        );

        let state = queue.to_state_message();
        assert_eq!(state.items.len(), 1);
        assert_eq!(state.items[0].url, "b");
        assert_eq!(
            state.items[0].title, None,
            "a stale lookup for the cleared entry must not overwrite the new entry's metadata"
        );
        assert_eq!(state.items[0].duration_secs, None);
        assert_eq!(
            state.items[0].thumbnail, None,
            "a stale lookup for the cleared entry must not overwrite the new entry's thumbnail"
        );
    }

    /// `push`'s `thumbnail` argument (resolved synchronously by the caller
    /// for an uploaded image's `file://` URL, see `Queue::push`'s doc
    /// comment) must round-trip into `QueueItemMessage.thumbnail` as-is, and
    /// a later `set_metadata` call (the YouTube async-lookup path) must be
    /// able to populate a thumbnail that started absent.
    #[test]
    fn to_state_message_carries_a_pushed_thumbnail_and_set_metadata_can_add_one_later() {
        let mut queue = Queue::default();
        queue.push(item("file:///images/abc.png"), Some("/images/abc".to_string()));
        let (index, id) = queue.push(item("https://youtu.be/jNQXAC9IVRw"), None);

        let state = queue.to_state_message();
        assert_eq!(state.items[0].thumbnail.as_deref(), Some("/images/abc"));
        assert_eq!(
            state.items[1].thumbnail, None,
            "a YouTube entry's thumbnail starts absent until the async lookup resolves"
        );

        queue.set_metadata(
            index,
            id,
            Some("A Charming Video".to_string()),
            Some(212.5),
            Some("https://i.ytimg.example/thumb.jpg".to_string()),
        );
        let state = queue.to_state_message();
        assert_eq!(
            state.items[1].thumbnail.as_deref(),
            Some("https://i.ytimg.example/thumb.jpg")
        );
    }

    #[test]
    fn jump_on_empty_or_unstarted_queue_is_a_no_op() {
        let mut queue = Queue::default();
        assert!(queue.jump_forward().is_none());
        assert!(queue.jump_backward().is_none());

        queue.push(item("a"), None);
        // Pushed but never started (position still `None`): a jump has
        // nothing to move relative to.
        assert!(queue.jump_forward().is_none());
        assert!(queue.jump_backward().is_none());
    }

    #[test]
    fn persisted_queue_round_trips_through_a_file() {
        let dir = std::env::temp_dir().join(format!("castoff-queue-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("queue.json");

        let mut queue = Queue::default();
        queue.push(item("a"), None);
        queue.push(item("b"), None);
        queue.set_position(Some(1));
        queue.save(Some(&path));

        let reloaded = Queue::load(Some(&path));
        assert_eq!(reloaded.position(), Some(1));
        let state = reloaded.to_state_message();
        assert_eq!(state.items.len(), 2);
        assert_eq!(state.items[1].url, "b");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_state_file_loads_as_an_empty_queue() {
        let path = std::env::temp_dir().join(format!(
            "castoff-queue-test-missing-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let queue = Queue::load(Some(&path));
        assert!(queue.to_state_message().items.is_empty());
        assert_eq!(queue.position(), None);
    }
}
