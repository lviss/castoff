//! Background video-metadata lookup for the play queue (see `queue.rs`'s
//! `QueueEntry` and `player.rs`'s `spawn_metadata_lookup`).
//!
//! The daemon never shells out to `yt-dlp` for *playback* -- mpv's bundled
//! `ytdl_hook` Lua script does that internally (see docs/DEVELOPMENT.md's
//! "How YouTube playback works"). Metadata is a separate concern: getting a title/length
//! to show in the queue does not need mpv to have loaded anything, so this
//! runs `yt-dlp` directly, the same already-assumed-present runtime
//! dependency `webpage.rs` treats `chromium` as (see `flake.nix`'s
//! `makeWrapper` PATH and `devShells.default`).

use std::process::{Command, Stdio};

use tracing::{debug, warn};

/// `yt-dlp`'s program name, or `CASTOFF_YTDLP` if set -- the same
/// env-override pattern `webpage.rs`'s `CASTOFF_BROWSER` uses, for a host
/// that wants to point at another `yt-dlp` build without rebuilding.
pub(crate) fn ytdlp_program() -> String {
    std::env::var("CASTOFF_YTDLP").unwrap_or_else(|_| "yt-dlp".to_string())
}

/// Hosts `yt-dlp`'s lookup is worth attempting for. Deliberately narrow
/// (YouTube only, matching the captain's ask) rather than "anything
/// `yt-dlp` might resolve": a Jellyfin stream or a local-file queue entry is
/// also handed to mpv on the media path, but shelling out to `yt-dlp` for
/// those would just be a wasted subprocess/network round-trip on every
/// queued item.
const YOUTUBE_HOSTS: [&str; 4] = ["youtube.com", "m.youtube.com", "music.youtube.com", "youtu.be"];

/// Whether `url` looks like a YouTube URL worth resolving title/length for
/// via `fetch_metadata`. A plain string/host check, not a network probe --
/// scoping only, see `YOUTUBE_HOSTS`.
pub(crate) fn is_youtube_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    let host_end = rest.find(['/', '?', '#', ':']).unwrap_or(rest.len());
    let host = rest[..host_end].to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    YOUTUBE_HOSTS.contains(&host)
}

/// A queued video's title, length and/or thumbnail URL, as resolved by
/// `fetch_metadata`. The three are independent: a live stream's `duration`
/// is `null` in `yt-dlp`'s JSON while its `title` resolves fine, so any
/// field alone may be present.
pub(crate) struct VideoMetadata {
    pub title: Option<String>,
    pub duration_secs: Option<f64>,
    /// A hosted thumbnail image URL for the queue to show directly (the
    /// Android app loads it itself; the daemon never fetches or proxies it)
    /// -- `yt-dlp -j`'s own `thumbnail` field, already an absolute URL on
    /// YouTube's CDN.
    pub thumbnail_url: Option<String>,
}

/// Run `yt-dlp -j` (JSON metadata dump, no download) on `url` and pull out
/// its `title`/`duration`/`thumbnail`. `None` on a failure to even
/// get/parse JSON -- `program` missing, non-zero exit, unparseable output --
/// since a failed lookup must leave the queue entry intact with the fields
/// merely absent (see `player.rs`'s `spawn_metadata_lookup`), never fail the
/// enqueue itself. Once the JSON parses, the three fields are extracted
/// independently and `Some` is returned as long as at least one resolved --
/// e.g. a live stream's `title` resolves with `duration: null` -- so a
/// resolvable title is never discarded just because duration isn't
/// available yet.
pub(crate) fn fetch_metadata(program: &str, url: &str) -> Option<VideoMetadata> {
    let output = Command::new(program)
        .args(["-j", "--no-playlist", "--no-warnings", "--skip-download"])
        .arg(url)
        .stdin(Stdio::null())
        .output();
    let output = match output {
        Ok(output) => output,
        Err(e) => {
            warn!(error = %e, program, url, "failed to run yt-dlp for queue metadata lookup");
            // `warn!` alone is silent under `cargo test` (no subscriber is installed outside
            // `main.rs`), so a test asserting on this `None` would have no way to tell this
            // case apart from the others below; `eprintln!` reaches cargo's captured output.
            eprintln!("fetch_metadata({program:?}, {url:?}): failed to spawn/run yt-dlp: {e}");
            return None;
        }
    };
    if !output.status.success() {
        debug!(
            status = ?output.status,
            stderr = %String::from_utf8_lossy(&output.stderr),
            url,
            "yt-dlp metadata lookup failed"
        );
        eprintln!(
            "fetch_metadata({program:?}, {url:?}): yt-dlp exited with {:?}, stderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        return None;
    }
    let value: serde_json::Value = match serde_json::from_slice(&output.stdout) {
        Ok(value) => value,
        Err(e) => {
            warn!(error = %e, url, "yt-dlp metadata output did not parse as JSON");
            eprintln!(
                "fetch_metadata({program:?}, {url:?}): yt-dlp output did not parse as JSON: {e}, stdout: {}",
                String::from_utf8_lossy(&output.stdout)
            );
            return None;
        }
    };
    let title = value
        .get("title")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let duration_secs = value.get("duration").and_then(|v| v.as_f64());
    let thumbnail_url = value
        .get("thumbnail")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    if title.is_none() && duration_secs.is_none() && thumbnail_url.is_none() {
        eprintln!(
            "fetch_metadata({program:?}, {url:?}): yt-dlp JSON parsed but had no title, duration or thumbnail: {value}"
        );
        return None;
    }
    Some(VideoMetadata {
        title,
        duration_secs,
        thumbnail_url,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Write a throwaway executable shell script standing in for `yt-dlp`:
    /// it ignores its arguments and just prints `stdout_json`, exiting with
    /// `exit_code` -- the same minimal fake `fetch_metadata` needs, without
    /// pulling in `player.rs`'s full headless-mpv test fixtures just to
    /// exercise this one function directly.
    ///
    /// Writes to a temporary name and `rename`s it into place rather than
    /// writing the final executable path directly: a write-then-immediately
    /// `exec` of the *same* path intermittently fails with `ETXTBSY` ("Text
    /// file busy") on this sandbox's filesystem, observed under concurrent
    /// test execution (several of these stub scripts being written and
    /// exec'd across threads at once) -- a transient write/exec race the
    /// `rename` sidesteps, since the kernel atomically swaps in an
    /// already-fully-written inode rather than racing writeback against the
    /// exec of a path that was just open for writing. The same technique
    /// `nix`'s own store uses for exactly this reason.
    fn stub_ytdlp(dir: &std::path::Path, stdout_json: &str, exit_code: i32) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let script = dir.join("yt-dlp");
        let tmp = dir.join("yt-dlp.tmp");
        std::fs::write(
            &tmp,
            format!("#!/bin/sh\ncat <<'EOF'\n{stdout_json}\nEOF\nexit {exit_code}\n"),
        )
        .expect("write stub yt-dlp");
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))
            .expect("make stub yt-dlp executable");
        std::fs::rename(&tmp, &script).expect("rename stub yt-dlp into place");
        script
    }

    fn scratch_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "castoff-metadata-test-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    #[test]
    fn fetch_metadata_extracts_title_duration_and_thumbnail() {
        let dir = scratch_dir("full");
        let ytdlp = stub_ytdlp(
            &dir,
            r#"{"title": "A Charming Video", "duration": 212.5, "thumbnail": "https://i.ytimg.example/thumb.jpg"}"#,
            0,
        );

        let metadata = fetch_metadata(&ytdlp.to_string_lossy(), "https://youtu.be/jNQXAC9IVRw")
            .expect("metadata must resolve");
        assert_eq!(metadata.title.as_deref(), Some("A Charming Video"));
        assert_eq!(metadata.duration_secs, Some(212.5));
        assert_eq!(
            metadata.thumbnail_url.as_deref(),
            Some("https://i.ytimg.example/thumb.jpg")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A thumbnail can resolve even when title/duration don't -- the three
    /// fields are independent, same as title/duration already were.
    #[test]
    fn fetch_metadata_keeps_a_thumbnail_with_no_title_or_duration() {
        let dir = scratch_dir("thumbnail-only");
        let ytdlp = stub_ytdlp(
            &dir,
            r#"{"thumbnail": "https://i.ytimg.example/thumb.jpg"}"#,
            0,
        );

        let metadata = fetch_metadata(&ytdlp.to_string_lossy(), "https://youtu.be/jNQXAC9IVRw")
            .expect("metadata must resolve from a thumbnail alone");
        assert_eq!(metadata.title, None);
        assert_eq!(metadata.duration_secs, None);
        assert_eq!(
            metadata.thumbnail_url.as_deref(),
            Some("https://i.ytimg.example/thumb.jpg")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_metadata_is_none_when_nothing_resolves() {
        let dir = scratch_dir("nothing");
        let ytdlp = stub_ytdlp(&dir, "{}", 0);

        assert!(fetch_metadata(&ytdlp.to_string_lossy(), "https://youtu.be/jNQXAC9IVRw").is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recognizes_youtube_urls_regardless_of_host_variant() {
        for url in [
            "https://www.youtube.com/watch?v=jNQXAC9IVRw",
            "https://youtube.com/watch?v=jNQXAC9IVRw",
            "https://m.youtube.com/watch?v=jNQXAC9IVRw",
            "https://music.youtube.com/watch?v=jNQXAC9IVRw",
            "https://youtu.be/jNQXAC9IVRw",
            "http://www.youtube.com/watch?v=jNQXAC9IVRw",
            "https://WWW.YOUTUBE.COM/watch?v=jNQXAC9IVRw",
        ] {
            assert!(is_youtube_url(url), "{url:?} must be recognized as YouTube");
        }
    }

    #[test]
    fn does_not_recognize_non_youtube_urls() {
        for url in [
            "https://jellyfin.example.invalid/stream/1",
            "file:///media/movie.mkv",
            "https://example.invalid/watch?v=jNQXAC9IVRw",
            "https://notyoutube.com/watch?v=jNQXAC9IVRw",
            "not a url",
        ] {
            assert!(
                !is_youtube_url(url),
                "{url:?} must not be recognized as YouTube"
            );
        }
    }
}
