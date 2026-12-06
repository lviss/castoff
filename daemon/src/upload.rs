//! The image upload/listing/serving HTTP endpoints: a small local server,
//! separate from the FCast TCP control port, that accepts one image per
//! upload request and hands it to `images::ImageStore`, and lets a client
//! list and fetch back what it (or a previous session) has stored.
//!
//! FCast's own wire format caps a frame at 32 KiB (`fcast.rs`'s doc
//! comment), nowhere near enough for a phone photo, and this daemon only
//! ever implements FCast as a private single-user protocol anyway (see
//! `queue.rs`'s doc comment) -- so rather than inventing a chunked-frame
//! extension to FCast, images travel over ordinary local HTTP instead, on
//! their own port (see docs/DEVELOPMENT.md's "Image uploads (private extension)"). The
//! Android app makes one `POST` per shared image, and uses the `GET` routes
//! here for its wallpapers screen and for a queue item's thumbnail.

use std::io::Read;
use std::sync::Arc;

use tiny_http::{Header, Method, Response, Server};
use tracing::{error, info, warn};

use crate::images::ImageStore;
use crate::player::ImageDeletion;

/// Default port the image upload server listens on, distinct from FCast's
/// `fcast::DEFAULT_PORT` (46899). Overridable with `CASTOFF_IMAGE_PORT`, the
/// same override pattern `fcast::DEFAULT_PORT`/`CASTOFF_PORT` already use.
pub const DEFAULT_UPLOAD_PORT: u16 = 46900;

/// The listing/upload route: `POST` to upload, `GET` to list every stored
/// image.
const IMAGES_PATH: &str = "/images";

/// Prefix of the per-image route: `GET {IMAGES_PATH_PREFIX}<id>` serves one
/// stored image's bytes.
const IMAGES_PATH_PREFIX: &str = "/images/";

/// Upper bound on one upload's body, generous enough for a full-resolution
/// phone photo while bounding how much memory one request can hold in
/// flight.
const MAX_UPLOAD_BYTES: usize = 32 * 1024 * 1024;

/// Start the upload server on `port`, blocking to bind before returning so a
/// bad port (already in use) is reported immediately rather than inside a
/// background thread nobody is watching -- the same contract `main.rs`'s
/// `TcpListener::bind` for the FCast port already has. The accept loop itself
/// runs on its own thread (`tiny_http::Server` is a synchronous, blocking
/// API, not a `tokio` one) for the daemon's lifetime; production never joins
/// it, the same as every other `main.rs`-spawned background task.
pub fn spawn(
    images: Arc<ImageStore>,
    deletion: Arc<dyn ImageDeletion>,
    port: u16,
) -> anyhow::Result<std::thread::JoinHandle<()>> {
    let server = Server::http(("0.0.0.0", port))
        .map_err(|e| anyhow::anyhow!("failed to bind image upload server on port {port}: {e}"))?;
    info!(port, path = IMAGES_PATH, "image upload server listening");
    Ok(std::thread::spawn(move || {
        for request in server.incoming_requests() {
            handle_request(&images, deletion.as_ref(), request);
        }
    }))
}

/// Route one HTTP request to the matching handler; anything else (wrong
/// method, unknown path) is `404`. Every response is best-effort
/// (`request`'s own error, if any, is logged rather than propagated -- there
/// is no client left to hand a further error to once `respond` itself has
/// failed).
fn handle_request(images: &ImageStore, deletion: &dyn ImageDeletion, request: tiny_http::Request) {
    let url = request.url().to_string();
    match (request.method(), url.as_str()) {
        (&Method::Post, IMAGES_PATH) => handle_upload(images, request),
        (&Method::Get, IMAGES_PATH) => handle_list(images, request),
        (&Method::Delete, IMAGES_PATH) => handle_delete_all(deletion, request),
        (&Method::Get, path) if path.starts_with(IMAGES_PATH_PREFIX) => {
            let id = &path[IMAGES_PATH_PREFIX.len()..];
            handle_get_image(images, request, id)
        }
        (&Method::Delete, path) if path.starts_with(IMAGES_PATH_PREFIX) => {
            let id = &path[IMAGES_PATH_PREFIX.len()..];
            handle_delete_image(deletion, request, id)
        }
        _ => respond(request, Response::empty(404)),
    }
}

/// `GET /images`: every stored image's id, content type and wallpaper tag
/// (see docs/DEVELOPMENT.md's "Image uploads (private extension)") -- the Android app's
/// source for its wallpapers screen.
fn handle_list(images: &ImageStore, request: tiny_http::Request) {
    let items: Vec<ImageListItem> = images
        .list()
        .into_iter()
        .map(|image| ImageListItem {
            id: image.id,
            content_type: image.content_type,
            wallpaper: image.wallpaper,
        })
        .collect();
    let json = serde_json::to_string(&items).unwrap_or_default();
    let mut response = Response::from_string(json);
    if let Ok(header) = Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]) {
        response.add_header(header);
    }
    respond(request, response);
}

/// `GET /images/<id>`: `id`'s stored bytes, with its original upload
/// `Content-Type` -- the byte source for both the wallpapers screen and a
/// queue item's thumbnail (an uploaded image queued as a playable item, see
/// `queue.rs`'s `QueueEntry.thumbnail`). `404` for an unknown id.
fn handle_get_image(images: &ImageStore, request: tiny_http::Request, id: &str) {
    let Some(image) = images.get(id) else {
        respond(request, Response::empty(404));
        return;
    };
    let Some(path) = images.path_for(id) else {
        respond(request, Response::empty(404));
        return;
    };
    match std::fs::read(&path) {
        Ok(bytes) => {
            let mut response = Response::from_data(bytes);
            if let Ok(header) =
                Header::from_bytes(&b"Content-Type"[..], image.content_type.as_bytes())
            {
                response.add_header(header);
            }
            respond(request, response);
        }
        Err(e) => {
            warn!(error = %e, id, ?path, "failed to read a stored image's bytes");
            respond(
                request,
                Response::from_string("failed to read stored image").with_status_code(500),
            );
        }
    }
}

/// `DELETE /images/<id>`: delete one stored image (the Wallpapers screen's
/// per-photo delete action), first removing any play-queue entry that plays
/// it directly (see `Player::delete_image`) so a deleted image never leaves
/// a broken queue item behind. `204` on success, `404` for an unknown id.
fn handle_delete_image(deletion: &dyn ImageDeletion, request: tiny_http::Request, id: &str) {
    match deletion.delete_image(id) {
        Ok(true) => respond(request, Response::empty(204)),
        Ok(false) => respond(request, Response::empty(404)),
        Err(e) => {
            warn!(error = %e, id, "failed to delete a stored image");
            respond(
                request,
                Response::from_string(e.to_string()).with_status_code(500),
            );
        }
    }
}

/// `DELETE /images`: delete every stored image (the Wallpapers screen's
/// "delete all" action), cleaning up the queue in one batched step rather
/// than once per image (see `Player::delete_all_images`'s own doc comment
/// for why). Always `204`, including when nothing was stored.
fn handle_delete_all(deletion: &dyn ImageDeletion, request: tiny_http::Request) {
    match deletion.delete_all_images() {
        Ok(()) => respond(request, Response::empty(204)),
        Err(e) => {
            warn!(error = %e, "failed to delete all stored images");
            respond(
                request,
                Response::from_string(e.to_string()).with_status_code(500),
            );
        }
    }
}

/// `POST /images`: accept one uploaded image. Only an `image/*`
/// `Content-Type` is accepted.
fn handle_upload(images: &ImageStore, mut request: tiny_http::Request) {
    if request
        .body_length()
        .is_some_and(|len| len > MAX_UPLOAD_BYTES)
    {
        respond(
            request,
            Response::from_string("upload too large").with_status_code(413),
        );
        return;
    }

    let content_type = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("content-type"))
        .map(|h| h.value.as_str().to_string())
        .unwrap_or_default();

    let mut body = Vec::new();
    // Read one more byte than the limit so an over-limit body is detected
    // here even when `Content-Length` was absent or understated, rather than
    // buffering an unbounded request into memory.
    match request
        .as_reader()
        .take(MAX_UPLOAD_BYTES as u64 + 1)
        .read_to_end(&mut body)
    {
        Ok(_) => {}
        Err(e) => {
            warn!(error = %e, "failed to read image upload body");
            respond(
                request,
                Response::from_string("failed to read request body").with_status_code(400),
            );
            return;
        }
    }
    if body.len() > MAX_UPLOAD_BYTES {
        respond(
            request,
            Response::from_string("upload too large").with_status_code(413),
        );
        return;
    }

    match images.store(&body, &content_type) {
        Ok(stored) => {
            let body = UploadResponse {
                id: stored.id.clone(),
                url: images.file_url_for(&stored.id).unwrap_or_default(),
                container: stored.content_type.clone(),
            };
            let json = serde_json::to_string(&body).unwrap_or_default();
            let mut response = Response::from_string(json);
            if let Ok(header) = Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
            {
                response.add_header(header);
            }
            respond(request, response);
        }
        Err(e) => {
            warn!(error = %e, "rejected an image upload");
            respond(request, Response::from_string(e.to_string()).with_status_code(400));
        }
    }
}

fn respond<R: std::io::Read>(request: tiny_http::Request, response: Response<R>) {
    if let Err(e) = request.respond(response) {
        error!(error = %e, "failed to write image upload response");
    }
}

/// The upload endpoint's success response: `id` is the stable identifier the
/// sender then references in an ordinary FCast `Play` (`url`/`container`
/// already filled in and ready to send as-is), or in `SetImageWallpaper` to
/// tag it for idle-screen rotation.
#[derive(Debug, serde::Serialize)]
struct UploadResponse {
    id: String,
    url: String,
    container: String,
}

/// One entry in `GET /images`'s JSON array response: just enough for the
/// Android app's wallpapers screen to list and identify each stored image
/// (the sender already knows `GET /images/<id>` fetches its bytes).
#[derive(Debug, serde::Serialize)]
#[cfg_attr(test, derive(serde::Deserialize))]
#[serde(rename_all = "camelCase")]
struct ImageListItem {
    id: String,
    content_type: String,
    wallpaper: bool,
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    use tiny_http::ListenAddr;

    use super::*;

    /// A minimal `ImageDeletion` that only deletes from the store, with no
    /// queue to clean up -- real queue-cleanup behavior belongs to
    /// `Player` and is covered by its own tests in `player.rs`, which
    /// already build a real headless mpv core for every test; this
    /// module's HTTP-plumbing tests deliberately avoid that dependency just
    /// to prove a route returns the right status code.
    struct ImageOnlyDeletion(Arc<ImageStore>);

    impl ImageDeletion for ImageOnlyDeletion {
        fn delete_image(&self, id: &str) -> anyhow::Result<bool> {
            Ok(self.0.delete(id))
        }

        fn delete_all_images(&self) -> anyhow::Result<()> {
            self.0.delete_all();
            Ok(())
        }
    }

    /// Bind the upload server on an OS-assigned ephemeral port and return
    /// that port, mirroring `main.rs`'s own `spawn_server` test helper.
    fn spawn_test_server(images: Arc<ImageStore>) -> u16 {
        let deletion: Arc<dyn ImageDeletion> = Arc::new(ImageOnlyDeletion(Arc::clone(&images)));
        let server = Server::http("127.0.0.1:0").expect("bind upload server");
        let ListenAddr::IP(addr) = server.server_addr() else {
            panic!("expected an IP listen address");
        };
        let port = addr.port();
        std::thread::spawn(move || {
            for request in server.incoming_requests() {
                handle_request(&images, deletion.as_ref(), request);
            }
        });
        port
    }

    /// A minimal raw HTTP/1.1 POST, since pulling in an HTTP client crate
    /// just for this one test would be more machinery than the request
    /// itself.
    fn post(port: u16, path: &str, content_type: &str, body: &[u8]) -> (u16, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: {content_type}\r\n\
             Content-Length: {len}\r\nConnection: close\r\n\r\n",
            len = body.len(),
        );
        stream.write_all(request.as_bytes()).expect("write request line");
        stream.write_all(body).expect("write body");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .expect("read response");
        let status: u16 = response
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse().ok())
            .expect("status line");
        let body = response
            .split("\r\n\r\n")
            .nth(1)
            .unwrap_or_default()
            .to_string();
        (status, body)
    }

    /// A minimal raw HTTP/1.1 GET, returning the raw response body bytes
    /// (not decoded as UTF-8, since `GET /images/<id>` serves arbitrary
    /// binary image data) along with the status code and `Content-Type`
    /// header value, if any.
    fn get(port: u16, path: &str) -> (u16, Option<String>, Vec<u8>) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).expect("write request");
        let mut response = Vec::new();
        stream.read_to_end(&mut response).expect("read response");
        let header_end = response
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("response must have a header/body separator");
        let header_text = String::from_utf8_lossy(&response[..header_end]).to_string();
        let status: u16 = header_text
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse().ok())
            .expect("status line");
        let content_type = header_text
            .lines()
            .find_map(|line| line.strip_prefix("Content-Type: ").map(str::to_string));
        let body = response[header_end + 4..].to_vec();
        (status, content_type, body)
    }

    /// A minimal raw HTTP/1.1 DELETE, returning just the status code -- the
    /// DELETE routes never return a body.
    fn delete(port: u16, path: &str) -> u16 {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        let request =
            format!("DELETE {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).expect("write request");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .expect("read response");
        response
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse().ok())
            .expect("status line")
    }

    #[test]
    fn uploading_an_image_stores_it_and_returns_a_usable_id() {
        let dir = std::env::temp_dir().join(format!(
            "castoff-upload-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let images = Arc::new(ImageStore::with_dir(dir.clone()));
        let port = spawn_test_server(Arc::clone(&images));

        let (status, body) = post(port, "/images", "image/png", b"fake png bytes");
        assert_eq!(status, 200, "body: {body}");

        let parsed: serde_json::Value = serde_json::from_str(&body).expect("valid JSON response");
        let id = parsed["id"].as_str().expect("response has an id");
        assert!(!id.is_empty());
        assert_eq!(parsed["container"], "image/png");
        assert!(parsed["url"].as_str().unwrap().starts_with("file://"));

        // The id is immediately usable to look the file back up, and the
        // bytes on disk are exactly what was uploaded.
        let path = images.path_for(id).expect("stored id must resolve");
        assert_eq!(std::fs::read(path).expect("read stored file"), b"fake png bytes");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_image_content_type_is_rejected() {
        let dir = std::env::temp_dir().join(format!(
            "castoff-upload-test-reject-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let images = Arc::new(ImageStore::with_dir(dir.clone()));
        let port = spawn_test_server(images);

        let (status, _) = post(port, "/images", "text/plain", b"not an image");
        assert_eq!(status, 400);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wrong_method_or_path_is_not_found() {
        let dir = std::env::temp_dir().join(format!(
            "castoff-upload-test-404-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let images = Arc::new(ImageStore::with_dir(dir.clone()));
        let port = spawn_test_server(images);

        let (status, _) = post(port, "/not-images", "image/png", b"x");
        assert_eq!(status, 404);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn listing_images_reports_every_stored_images_id_content_type_and_wallpaper_tag() {
        let dir = std::env::temp_dir().join(format!(
            "castoff-upload-test-list-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let images = Arc::new(ImageStore::with_dir(dir.clone()));
        let port = spawn_test_server(Arc::clone(&images));

        let (_, upload_body) = post(port, "/images", "image/png", b"first image bytes");
        let first_id = serde_json::from_str::<serde_json::Value>(&upload_body)
            .expect("valid JSON upload response")["id"]
            .as_str()
            .expect("response has an id")
            .to_string();
        post(port, "/images", "image/jpeg", b"second image bytes");
        assert!(images.set_wallpaper(&first_id, true), "id must be found");

        let (status, _, body) = get(port, "/images");
        assert_eq!(status, 200);
        let listed: Vec<ImageListItem> =
            serde_json::from_slice(&body).expect("valid JSON list response");
        assert_eq!(listed.len(), 2);
        let first = listed
            .iter()
            .find(|i| i.id == first_id)
            .expect("first uploaded image must be listed");
        assert_eq!(first.content_type, "image/png");
        assert!(first.wallpaper, "wallpaper tag must be reflected in the listing");
        let second = listed
            .iter()
            .find(|i| i.id != first_id)
            .expect("second uploaded image must be listed");
        assert_eq!(second.content_type, "image/jpeg");
        assert!(!second.wallpaper);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn listing_images_with_nothing_stored_is_an_empty_array() {
        let dir = std::env::temp_dir().join(format!(
            "castoff-upload-test-list-empty-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let images = Arc::new(ImageStore::with_dir(dir.clone()));
        let port = spawn_test_server(images);

        let (status, _, body) = get(port, "/images");
        assert_eq!(status, 200);
        assert_eq!(body, b"[]");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn getting_a_stored_image_by_id_returns_its_bytes_and_content_type() {
        let dir = std::env::temp_dir().join(format!(
            "castoff-upload-test-get-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let images = Arc::new(ImageStore::with_dir(dir.clone()));
        let port = spawn_test_server(Arc::clone(&images));

        let (_, upload_body) = post(port, "/images", "image/png", b"exact stored bytes");
        let id = serde_json::from_str::<serde_json::Value>(&upload_body)
            .expect("valid JSON upload response")["id"]
            .as_str()
            .expect("response has an id")
            .to_string();

        let (status, content_type, body) = get(port, &format!("/images/{id}"));
        assert_eq!(status, 200);
        assert_eq!(content_type.as_deref(), Some("image/png"));
        assert_eq!(body, b"exact stored bytes");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn getting_an_unknown_image_id_is_not_found() {
        let dir = std::env::temp_dir().join(format!(
            "castoff-upload-test-get-404-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let images = Arc::new(ImageStore::with_dir(dir.clone()));
        let port = spawn_test_server(images);

        let (status, _, _) = get(port, "/images/does-not-exist");
        assert_eq!(status, 404);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deleting_a_stored_image_by_id_removes_it_and_returns_no_content() {
        let dir = std::env::temp_dir().join(format!(
            "castoff-upload-test-delete-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let images = Arc::new(ImageStore::with_dir(dir.clone()));
        let port = spawn_test_server(Arc::clone(&images));

        let (_, upload_body) = post(port, "/images", "image/png", b"to be deleted");
        let id = serde_json::from_str::<serde_json::Value>(&upload_body)
            .expect("valid JSON upload response")["id"]
            .as_str()
            .expect("response has an id")
            .to_string();

        let status = delete(port, &format!("/images/{id}"));
        assert_eq!(status, 204);

        let (status, _, _) = get(port, &format!("/images/{id}"));
        assert_eq!(status, 404, "the deleted image must no longer be fetchable");
        assert!(images.get(&id).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deleting_an_unknown_image_id_is_not_found() {
        let dir = std::env::temp_dir().join(format!(
            "castoff-upload-test-delete-404-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let images = Arc::new(ImageStore::with_dir(dir.clone()));
        let port = spawn_test_server(images);

        let status = delete(port, "/images/does-not-exist");
        assert_eq!(status, 404);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deleting_all_images_removes_every_stored_image() {
        let dir = std::env::temp_dir().join(format!(
            "castoff-upload-test-delete-all-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let images = Arc::new(ImageStore::with_dir(dir.clone()));
        let port = spawn_test_server(Arc::clone(&images));
        post(port, "/images", "image/png", b"first");
        post(port, "/images", "image/jpeg", b"second");
        assert_eq!(images.list().len(), 2, "precondition: two images stored");

        let status = delete(port, "/images");
        assert_eq!(status, 204);

        assert!(images.list().is_empty(), "every stored image must be gone");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deleting_all_images_with_nothing_stored_is_still_no_content() {
        let dir = std::env::temp_dir().join(format!(
            "castoff-upload-test-delete-all-empty-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let images = Arc::new(ImageStore::with_dir(dir.clone()));
        let port = spawn_test_server(images);

        let status = delete(port, "/images");
        assert_eq!(status, 204);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
