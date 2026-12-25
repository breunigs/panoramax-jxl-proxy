use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
};

use axum::{
    body::Body,
    extract::State,
    http::{
        header, HeaderMap, HeaderValue, StatusCode, Uri,
    },
    response::{IntoResponse, Response},
    routing::any,
    Router,
};
use clap::Parser;
use image::{imageops::FilterType, ImageReader};
use tokio::{
    fs,
    sync::Semaphore,
};
use tracing::{error, info};

#[derive(Parser, Debug, Clone)]
struct Args {
    /// Address on which the proxy listens.
    #[arg(long, default_value = "127.0.0.1:5001")]
    listen: SocketAddr,

    /// Root directory containing permanent HD images.
    #[arg(long)]
    permanent_root: PathBuf,

    /// Root directory containing derivative images.
    #[arg(long)]
    derivatives_root: PathBuf,

    /// JPEG quality used for generated fallback images.
    ///
    /// Matches geovisio's
    /// PICTURE_PROCESS_DEFAULT_DERIVATIVES_JPEG_QUALITY, so a
    /// transcoded derivative is no larger than the JPEG that is
    /// losslessly stored inside it.
    #[arg(long, default_value_t = 75)]
    jpeg_quality: u8,

    /// Sources at or below this size are served unchanged. Anything
    /// larger is resized and re-encoded as JPEG, whatever the client
    /// accepts, to keep a single response from being enormous.
    #[arg(long, default_value_t = 2 * 1024 * 1024)]
    passthrough_bytes: u64,

    /// Width that oversized sources are resized down to.
    #[arg(long, default_value_t = 2048)]
    resize_width: u32,

    /// `djxl` used to rebuild the original JPEG out of a losslessly
    /// recompressed file. Set to an empty string to always decode
    /// and re-encode instead.
    #[arg(long, default_value = "djxl")]
    djxl: String,
}

#[derive(Clone)]
struct AppState {
    permanent_root: PathBuf,
    derivatives_root: PathBuf,
    jpeg_quality: u8,
    passthrough_bytes: u64,
    resize_width: u32,
    djxl: String,

    /// Maximum number of simultaneous JXL -> JPEG conversions.
    conversion_slots: Arc<Semaphore>,
}

#[derive(Debug)]
enum AppError {
    NotFound,
    Conversion,
    Internal,
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::NotFound => (
                StatusCode::NOT_FOUND,
                "Not found",
            ),
            Self::Conversion => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Image conversion failed",
            ),
            Self::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error",
            ),
        };

        (status, message).into_response()
    }
}

#[derive(Debug)]
struct PicturePath {
    a: String,
    b: String,
    c: String,
    d: String,
    uuid: String,
    kind: PictureKind,
}

#[derive(Debug)]
enum PictureKind {
    Hd,
    Sd,
    Thumb,
}

impl PictureKind {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "hd" => Some(Self::Hd),
            "sd" => Some(Self::Sd),
            "thumb" => Some(Self::Thumb),
            _ => None,
        }
    }

    /// File stem inside the derivatives directory, or `None` for
    /// the HD original, which lives in the permanent tree instead.
    fn derivative_name(&self) -> Option<&'static str> {
        match self {
            Self::Hd => None,
            Self::Sd => Some("sd"),
            Self::Thumb => Some("thumb"),
        }
    }
}

impl PicturePath {
    fn parse(path: &str) -> Option<Self> {
        let path = path.strip_prefix("/api/pictures/")?;

        let parts: Vec<&str> = path.split('/').collect();

        match parts.as_slice() {
            // The form Panoramax requests:
            //   /api/pictures/<uuid>/<kind>.jpg
            [uuid, filename] => {
                Self::parse_flat(uuid, filename)
            }

            // The sharded form, matching the directory
            // layout on disk:
            //   /api/pictures/aa/bb/cc/dd/<uuid>.<kind>.jpg
            [a, b, c, d, filename] => {
                Self::parse_sharded(a, b, c, d, filename)
            }

            _ => None,
        }
    }

    /// Derives the four shard directories from the first
    /// group of the UUID, the way the storage layout does.
    fn parse_flat(uuid: &str, filename: &str) -> Option<Self> {
        let kind =
            PictureKind::parse(filename.strip_suffix(".jpg")?)?;

        let (shard, rest) = uuid.split_once('-')?;

        if shard.len() != 8 || !is_lower_hex(shard) {
            return None;
        }

        if !valid_uuid(rest) {
            return None;
        }

        Some(Self {
            a: shard[0..2].to_owned(),
            b: shard[2..4].to_owned(),
            c: shard[4..6].to_owned(),
            d: shard[6..8].to_owned(),
            uuid: rest.to_owned(),
            kind,
        })
    }

    fn parse_sharded(
        a: &str,
        b: &str,
        c: &str,
        d: &str,
        filename: &str,
    ) -> Option<Self> {
        // The four shard components must be exactly two
        // lowercase hexadecimal characters.
        for part in [a, b, c, d] {
            if part.len() != 2 || !is_lower_hex(part) {
                return None;
            }
        }

        let filename = filename.strip_suffix(".jpg")?;

        let (uuid, kind) = filename.rsplit_once('.')?;

        if !valid_uuid(uuid) {
            return None;
        }

        let kind = PictureKind::parse(kind)?;

        Some(Self {
            a: a.to_owned(),
            b: b.to_owned(),
            c: c.to_owned(),
            d: d.to_owned(),
            uuid: uuid.to_owned(),
            kind,
        })
    }

    /// The HD original in the permanent tree:
    ///   <permanent>/aa/bb/cc/dd/<uuid>.<extension>
    fn permanent_path(
        &self,
        state: &AppState,
        extension: &str,
    ) -> PathBuf {
        state
            .permanent_root
            .join(&self.a)
            .join(&self.b)
            .join(&self.c)
            .join(&self.d)
            .join(format!("{}.{extension}", self.uuid))
    }

    /// A derivative in the derivatives tree:
    ///   <derivates>/aa/bb/cc/dd/<uuid>/<name>.<extension>
    fn derivative_path(
        &self,
        state: &AppState,
        name: &str,
        extension: &str,
    ) -> PathBuf {
        state
            .derivatives_root
            .join(&self.a)
            .join(&self.b)
            .join(&self.c)
            .join(&self.d)
            .join(&self.uuid)
            .join(format!("{name}.{extension}"))
    }

    /// Files that may satisfy this request, best first.
    ///
    /// A derivative that was never generated falls back to the HD
    /// original. That is heavier to serve, but the viewer derives
    /// its geometry from whatever image it loads, so a stand-in of
    /// a different size displays correctly.
    fn candidates(&self, state: &AppState) -> Vec<PathBuf> {
        let mut paths = Vec::with_capacity(4);

        if let Some(name) = self.kind.derivative_name() {
            paths.push(self.derivative_path(state, name, "jxl"));
            paths.push(self.derivative_path(state, name, "jpg"));
        }

        paths.push(self.permanent_path(state, "jxl"));
        paths.push(self.permanent_path(state, "jpg"));

        paths
    }
}

fn is_lower_hex(s: &str) -> bool {
    s.bytes().all(|b| {
        matches!(b, b'0'..=b'9' | b'a'..=b'f')
    })
}

fn valid_uuid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();

    if parts.len() != 4 {
        return false;
    }

    if parts[0].len() != 4
        || parts[1].len() != 4
        || parts[2].len() != 4
        || parts[3].len() != 12
    {
        return false;
    }

    parts.iter().all(|part| is_lower_hex(part))
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    // Register JPEG XL support with the `image` crate.
    jxl_image_rs_integration::register_image_decoding_hook();

    let args = Args::parse();

    let state = AppState {
        permanent_root: args.permanent_root,
        derivatives_root: args.derivatives_root,
        jpeg_quality: args.jpeg_quality,
        passthrough_bytes: args.passthrough_bytes,
        resize_width: args.resize_width,
        djxl: args.djxl,

        // Never run more than two JPEG conversions simultaneously.
        conversion_slots: Arc::new(Semaphore::new(2)),
    };

    let app = Router::new()
        .fallback(any(handler))
        .with_state(state);

    info!("listening on {}", args.listen);

    let listener = tokio::net::TcpListener::bind(args.listen)
        .await
        .expect("failed to bind listening socket");

    axum::serve(listener, app)
        .await
        .expect("server failed");
}

async fn handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, AppError> {
    let Some(image) = PicturePath::parse(uri.path()) else {
        return Err(AppError::NotFound);
    };

    let candidates = image.candidates(&state);

    let Some(source) =
        candidates.iter().find(|path| path.is_file())
    else {
        return Err(AppError::NotFound);
    };

    if source.starts_with(&state.permanent_root)
        && image.kind.derivative_name().is_some()
    {
        info!(
            path = ?source,
            "derivative missing, serving HD original instead"
        );
    }

    let bytes = fs::metadata(source)
        .await
        .map_err(|_| AppError::NotFound)?
        .len();

    // Anything oversized is resized and re-encoded, regardless of
    // what the client accepts: one response should not be huge.
    let resize = if bytes > state.passthrough_bytes {
        Some(state.resize_width)
    } else {
        // Within budget, so serve the stored bytes untouched where
        // the client can read them.
        if source.extension() != Some("jxl".as_ref()) {
            return serve_file(source, "image/jpeg").await;
        }

        if accepts_jxl(&headers) {
            return serve_file(source, "image/jxl").await;
        }

        // Legacy browser: transcode at full resolution.
        None
    };

    // Only two conversions may run simultaneously. Requests
    // beyond that wait asynchronously for a semaphore permit.
    let permit = state
        .conversion_slots
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| AppError::Internal)?;

    let input = source.clone();
    let quality = state.jpeg_quality;
    let djxl = state.djxl.clone();

    let jpeg = tokio::task::spawn_blocking(move || {
        // Keep the permit alive for the entire conversion.
        let result =
            render_jpeg(&input, quality, resize, &djxl);

        drop(permit);

        result
    })
    .await
    .map_err(|_| AppError::Internal)?
    .map_err(|error| {
        error!(
            path = ?source,
            error = %error,
            "JPEG conversion failed"
        );

        AppError::Conversion
    })?;

    let mut response = Response::new(Body::from(jpeg));

    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("image/jpeg"),
    );

    response.headers_mut().insert(
        header::VARY,
        HeaderValue::from_static("Accept"),
    );

    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(
            "public, max-age=604800, immutable",
        ),
    );

    Ok(response)
}

fn accepts_jxl(headers: &HeaderMap) -> bool {
    let Some(value) = headers.get(header::ACCEPT) else {
        return false;
    };

    let Ok(value) = value.to_str() else {
        return false;
    };

    value
        .split(',')
        .any(|part| {
            let mut pieces = part.split(';');

            let mime = pieces
                .next()
                .map(str::trim)
                .unwrap_or("");

            if !mime.eq_ignore_ascii_case("image/jxl") {
                return false;
            }

            // Respect an explicit q=0.
            for parameter in pieces {
                let parameter = parameter.trim();

                if let Some(q) = parameter.strip_prefix("q=") {
                    if let Ok(q) = q.trim().parse::<f32>() {
                        return q > 0.0;
                    }
                }
            }

            true
        })
}

async fn serve_file(
    path: &Path,
    content_type: &'static str,
) -> Result<Response, AppError> {
    let bytes = fs::read(path)
        .await
        .map_err(|_| AppError::NotFound)?;

    let mut response = Response::new(Body::from(bytes));

    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type),
    );

    response.headers_mut().insert(
        header::VARY,
        HeaderValue::from_static("Accept"),
    );

    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(
            "public, max-age=604800, immutable",
        ),
    );

    Ok(response)
}

/// Produces JPEG bytes for `input`.
///
/// Where nothing has to be scaled and the file carries JPEG
/// reconstruction data, the original JPEG is rebuilt bit-for-bit.
/// That is both lossless and far cheaper than decoding to pixels and
/// compressing again, which matters because the viewer loads its
/// panorama textures over XHR and so never advertises `image/jxl`.
///
/// Everything else is decoded and re-encoded.
fn render_jpeg(
    input: &Path,
    quality: u8,
    resize: Option<u32>,
    djxl: &str,
) -> Result<
    Vec<u8>,
    Box<dyn std::error::Error + Send + Sync>,
> {
    if resize.is_none()
        && !djxl.is_empty()
        && has_jpeg_reconstruction(input)
    {
        if let Some(jpeg) = reconstruct_jpeg(input, djxl) {
            return Ok(jpeg);
        }
    }

    encode_jpeg(input, quality, resize)
}

/// True when `path` is a JPEG XL container holding a `jbrd` box: the
/// reconstruction data needed to rebuild the original JPEG exactly.
///
/// Only box headers are read, so this costs a handful of short seeks.
/// Note that `djxl` happily re-encodes a file without one, at its own
/// choice of quality, so asking it blindly would quietly ignore
/// `--jpeg-quality`.
fn has_jpeg_reconstruction(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };

    // A bare codestream carries no boxes at all. Only the container
    // format can, and it opens with a 12-byte signature box.
    let mut signature = [0u8; 12];

    if file.read_exact(&mut signature).is_err() {
        return false;
    }

    if &signature[4..8] != b"JXL " {
        return false;
    }

    let mut offset = 12u64;

    loop {
        if file.seek(SeekFrom::Start(offset)).is_err() {
            return false;
        }

        let mut header = [0u8; 8];

        if file.read_exact(&mut header).is_err() {
            return false;
        }

        if &header[4..8] == b"jbrd" {
            return true;
        }

        let mut size = u64::from(u32::from_be_bytes(
            header[..4].try_into().unwrap(),
        ));

        // A size of 1 means the real 64-bit size follows the header;
        // 0 means the box runs to the end of the file, so nothing
        // can come after it.
        if size == 1 {
            let mut extended = [0u8; 8];

            if file.read_exact(&mut extended).is_err() {
                return false;
            }

            size = u64::from_be_bytes(extended);
        }

        if size < 8 {
            return false;
        }

        offset += size;
    }
}

/// Rebuilds the original JPEG from a losslessly recompressed file.
fn reconstruct_jpeg(
    input: &Path,
    djxl: &str,
) -> Option<Vec<u8>> {
    let output = Command::new(djxl)
        .arg(input)
        .arg("-")
        .args(["--output_format", "jpeg", "--quiet"])
        .stderr(Stdio::null())
        .output()
        .ok()?;

    (output.status.success() && !output.stdout.is_empty())
        .then_some(output.stdout)
}

/// Decodes `input` (JPEG XL or JPEG) and encodes it as JPEG,
/// optionally scaling it down to `resize` pixels wide first.
fn encode_jpeg(
    input: &Path,
    quality: u8,
    resize: Option<u32>,
) -> Result<
    Vec<u8>,
    Box<dyn std::error::Error + Send + Sync>,
> {
    let image = ImageReader::open(input)?
        .with_guessed_format()?
        .decode()?;

    // Triangle is the cheapest filter that still looks acceptable;
    // these are fallbacks generated under a request, not archival
    // derivatives.
    let image = match resize {
        Some(width) if image.width() > width => {
            let height =
                image.height() * width / image.width();

            // resize() fits inside a box and can land a pixel short
            // of the target width; resize_exact pins it, the way
            // geovisio's createSDPicture does.
            image.resize_exact(
                width,
                height.max(1),
                FilterType::Triangle,
            )
        }
        _ => image,
    };

    let mut output = Vec::new();

    {
        let mut writer = std::io::Cursor::new(&mut output);

        let encoder =
            image::codecs::jpeg::JpegEncoder::new_with_quality(
                &mut writer,
                quality,
            );

        image.write_with_encoder(encoder)?;
    }

    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> AppState {
        AppState {
            permanent_root: PathBuf::from("/pics/permanent"),
            derivatives_root: PathBuf::from("/pics/derivates"),
            jpeg_quality: 75,
            passthrough_bytes: 2 * 1024 * 1024,
            resize_width: 2048,
            djxl: "djxl".to_owned(),
            conversion_slots: Arc::new(Semaphore::new(2)),
        }
    }

    fn candidates(path: &str) -> Vec<String> {
        PicturePath::parse(path)
            .expect("path should parse")
            .candidates(&state())
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn sd_falls_back_to_the_hd_original() {
        assert_eq!(
            candidates(
                "/api/pictures/2cf77750-1614-4f00-8f4d-40159f2e4997/sd.jpg"
            ),
            vec![
                "/pics/derivates/2c/f7/77/50/1614-4f00-8f4d-40159f2e4997/sd.jxl",
                "/pics/derivates/2c/f7/77/50/1614-4f00-8f4d-40159f2e4997/sd.jpg",
                "/pics/permanent/2c/f7/77/50/1614-4f00-8f4d-40159f2e4997.jxl",
                "/pics/permanent/2c/f7/77/50/1614-4f00-8f4d-40159f2e4997.jpg",
            ]
        );
    }

    #[test]
    fn thumb_lives_beside_sd_and_falls_back_too() {
        assert_eq!(
            candidates(
                "/api/pictures/2cf77750-1614-4f00-8f4d-40159f2e4997/thumb.jpg"
            ),
            vec![
                "/pics/derivates/2c/f7/77/50/1614-4f00-8f4d-40159f2e4997/thumb.jxl",
                "/pics/derivates/2c/f7/77/50/1614-4f00-8f4d-40159f2e4997/thumb.jpg",
                "/pics/permanent/2c/f7/77/50/1614-4f00-8f4d-40159f2e4997.jxl",
                "/pics/permanent/2c/f7/77/50/1614-4f00-8f4d-40159f2e4997.jpg",
            ]
        );
    }

    #[test]
    fn sharded_form_resolves_the_same_way() {
        assert_eq!(
            candidates(
                "/api/pictures/2c/f7/77/50/1614-4f00-8f4d-40159f2e4997.thumb.jpg"
            ),
            candidates(
                "/api/pictures/2cf77750-1614-4f00-8f4d-40159f2e4997/thumb.jpg"
            )
        );
    }

    #[test]
    fn hd_never_looks_in_the_derivatives_tree() {
        assert_eq!(
            candidates(
                "/api/pictures/2cf77750-1614-4f00-8f4d-40159f2e4997/hd.jpg"
            ),
            vec![
                "/pics/permanent/2c/f7/77/50/1614-4f00-8f4d-40159f2e4997.jxl",
                "/pics/permanent/2c/f7/77/50/1614-4f00-8f4d-40159f2e4997.jpg",
            ]
        );
    }

    #[test]
    fn rejects_bad_paths() {
        for path in [
            // Unknown size.
            "/api/pictures/2cf77750-1614-4f00-8f4d-40159f2e4997/huge.jpg",
            // Not a JPEG request.
            "/api/pictures/2cf77750-1614-4f00-8f4d-40159f2e4997/thumb.png",
            // Uppercase hexadecimal.
            "/api/pictures/2CF77750-1614-4f00-8f4d-40159f2e4997/thumb.jpg",
            // Malformed UUID.
            "/api/pictures/2cf7775-1614-4f00-8f4d-40159f2e4997/thumb.jpg",
            "/api/pictures/2cf77750-1614-4f00-8f4d/thumb.jpg",
            // Traversal attempts.
            "/api/pictures/../../etc/passwd/thumb.jpg",
            "/api/pictures/2cf77750-1614-4f00-8f4d-40159f2e4997/../thumb.jpg",
            // Wrong prefix.
            "/pictures/2cf77750-1614-4f00-8f4d-40159f2e4997/thumb.jpg",
        ] {
            assert!(
                PicturePath::parse(path).is_none(),
                "expected {path} to be rejected"
            );
        }
    }
}
