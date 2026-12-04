//! The whisper.cpp sidecar (`docs/omnix.md` 4.13): no whisper sidecar is
//! reachable unless it is fetched. This
//! module fetches a pinned `whisper-server` build for Windows x64, verifies
//! it byte for byte before it ever runs, and starts it as a child process.
//! It follows the same pattern as the browser sidecar, pinned under the
//! data directory: a version pinned in code, installed by
//! an explicit `setup` step a user runs, never resolved or fetched at
//! runtime. Unlike the browser sidecar (an npm package `node` unpacks),
//! whisper.cpp ships a plain zip; this module shells out to `tar` (bundled
//! with Windows since 1803, no new crate) to unpack it, the same "reuse an
//! OS tool instead of adding a dependency" call the browser sidecar makes
//! for `npm`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use reqwest::blocking::Client;
use sha2::{Digest, Sha256};

/// `ggml-org/whisper.cpp`'s numbered build tag that publishes prebuilt
/// Windows binaries (its dotted `vX.Y.Z` tags publish source only), fetched
/// 2026-09-26 from `GET /repos/ggml-org/whisper.cpp/releases`.
pub const WHISPER_TAG: &str = "b5130";
pub const WHISPER_ASSET: &str = "whisper-bin-x64.zip";
/// GitHub does not publish a checksum for this asset; this is the sha256
/// this module itself computed over the file downloaded from the URL below
/// on 2026-09-26, pinned here so a later fetch of the same tag is verified
/// against a known-good value rather than trusted on the wire.
pub const WHISPER_ASSET_SHA256: &str =
    "f9ec6c52a2e949b62ab51fa21d0d497958f9e41c3010c157c4e42932d5316f3c";
pub const WHISPER_ASSET_SIZE: u64 = 8_573_270;

fn whisper_asset_url() -> String {
    format!(
        "https://github.com/ggml-org/whisper.cpp/releases/download/{WHISPER_TAG}/{WHISPER_ASSET}"
    )
}

/// `ggerganov/whisper.cpp` on Hugging Face, the English-only base model
/// `docs/omnix.md` 4.13 names for the local engine's default. Hugging Face
/// serves this file through its Xet backend, whose `X-Linked-ETag` is the
/// file's own sha256 (fetched 2026-09-26 with a HEAD request); pinned here
/// the same way the zip's sha256 is pinned above.
pub const MODEL_URL: &str =
    "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.en.bin";
pub const MODEL_NAME: &str = "ggml-base.en.bin";
pub const MODEL_SHA256: &str = "a03779c86df3323075f5e796cb2ce5029f00ec8869eee3fdfb897afe36c6d002";
pub const MODEL_SIZE: u64 = 147_964_211;

/// The Windows CUDA build of the same `WHISPER_TAG` release (`docs/omnix.md`
/// 4.13's "the CUDA build of the same
/// whisper.cpp release ... measured by the same bench before either becomes
/// the default"). ggml-org's own release workflow
/// (`.github/workflows/release.yml`, `windows-cuda` job) builds this against
/// CUDA toolkit 12.4.0 and its "Copy CUDA DLLs" step copies every DLL from
/// that toolkit's `bin/` (cudart, cublas, nvrtc, ...) into the same
/// `Release/` folder the binary ships from, so this one zip is
/// self-contained: no separate cudart zip to fetch, no CUDA toolkit to
/// install. It needs an NVIDIA driver that supports CUDA 12.4 or newer (a
/// newer driver runs an older CUDA runtime). Its CMake CUDA architecture
/// list (`ggml/src/ggml-cuda/CMakeLists.txt`) tops out at `90-virtual`
/// (Hopper, PTX only) because Blackwell's `120a-real` needs CUDA toolkit
/// 12.8 or newer; on a Blackwell GPU (sm_120) the driver JIT-compiles that
/// PTX on first launch instead of running a native Blackwell kernel, which
/// costs a one-time warm-up, not a hard failure. The sha256 below is this module's own, computed over
/// the 674,539,285 bytes downloaded from the URL below on 2026-09-27.
pub const WHISPER_CUDA_ASSET: &str = "whisper-cublas-12.4.0-bin-x64.zip";
pub const WHISPER_CUDA_ASSET_SHA256: &str =
    "af520ddd034d985b55dfeea3e465ed93653ba2aee1a55e865033edc548c272a7";
pub const WHISPER_CUDA_ASSET_SIZE: u64 = 674_539_285;

fn whisper_cuda_asset_url() -> String {
    format!(
        "https://github.com/ggml-org/whisper.cpp/releases/download/{WHISPER_TAG}/{WHISPER_CUDA_ASSET}"
    )
}

/// `ggerganov/whisper.cpp` on Hugging Face, the English-only tiny model: the
/// the other candidate alongside the CUDA build (`docs/omnix.md`
/// 4.13). This module downloaded and hashed the file itself on 2026-09-27
/// (it matched Hugging Face's own `X-Linked-ETag` for the same file).
pub const MODEL_TINY_EN_URL: &str =
    "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-tiny.en.bin";
pub const MODEL_TINY_EN_NAME: &str = "ggml-tiny.en.bin";
pub const MODEL_TINY_EN_SHA256: &str =
    "921e4cf8686fdd993dcd081a5da5b6c365bfde1162e72b08d75ac75289920b1f";
pub const MODEL_TINY_EN_SIZE: u64 = 77_704_715;

/// `ggerganov/whisper.cpp` on Hugging Face, the English-only small model:
/// the third `--model` choice `setup dictation --download` accepts, not
/// part of the four measured cells. Pinned the same way `MODEL_*`
/// above is (a HEAD request's `X-Linked-ETag`, fetched 2026-09-27), since
/// this module never downloads it itself.
pub const MODEL_SMALL_EN_URL: &str =
    "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small.en.bin";
pub const MODEL_SMALL_EN_NAME: &str = "ggml-small.en.bin";
pub const MODEL_SMALL_EN_SHA256: &str =
    "c6138d6d58ecc8322097e0f987c32f1be8bb0a18532a3f88f734d1bbf9c41e5d";
pub const MODEL_SMALL_EN_SIZE: u64 = 487_614_201;

pub const DEFAULT_PORT: u16 = 8178;
pub const DEFAULT_HOST: &str = "127.0.0.1";

/// Which `whisper-server` binary is installed: the CPU build this crate has
/// downloaded first, or the CUDA build.
/// Both zips unpack to the same `Release/` folder (`Paths::extracted`), one
/// install replacing the other, since a person iterating through the
/// build and model cells switches build far less often than model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Build {
    Cpu,
    Cuda,
}

impl Build {
    fn asset(self) -> (&'static str, String, &'static str, u64) {
        match self {
            Build::Cpu => (
                WHISPER_ASSET,
                whisper_asset_url(),
                WHISPER_ASSET_SHA256,
                WHISPER_ASSET_SIZE,
            ),
            Build::Cuda => (
                WHISPER_CUDA_ASSET,
                whisper_cuda_asset_url(),
                WHISPER_CUDA_ASSET_SHA256,
                WHISPER_CUDA_ASSET_SIZE,
            ),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Build::Cpu => "cpu",
            Build::Cuda => "cuda",
        }
    }
}

/// The three models `--model` accepts (`tiny.en`, `base.en`, `small.en`).
/// `tiny.en` is the default as of the CUDA build: all four measured cells (CPU/CUDA times `base.en`/`tiny.en`)
/// passed the 700 ms bar with zero word errors on the GPU machine they were measured on, so the
/// tie-break fell to speed, and `tiny.en` beat `base.en` on both builds
/// (0.352s vs 0.674s on CPU, 0.200s vs 0.240s on CUDA). `base.en` was the
/// default before the CUDA build was measured.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Model {
    #[default]
    TinyEn,
    BaseEn,
    SmallEn,
}

/// Every model this module knows how to fetch, in the order a doctor row or
/// a "which model is installed" scan should check them.
pub const ALL_MODELS: [Model; 3] = [Model::TinyEn, Model::BaseEn, Model::SmallEn];

impl Model {
    pub fn parse(name: &str) -> Result<Model> {
        match name {
            "tiny.en" => Ok(Model::TinyEn),
            "base.en" => Ok(Model::BaseEn),
            "small.en" => Ok(Model::SmallEn),
            other => bail!("unknown dictation model `{other}` (tiny.en, base.en, small.en)"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Model::TinyEn => "tiny.en",
            Model::BaseEn => "base.en",
            Model::SmallEn => "small.en",
        }
    }

    fn asset(self) -> (&'static str, String, &'static str, u64) {
        match self {
            Model::TinyEn => (
                MODEL_TINY_EN_NAME,
                MODEL_TINY_EN_URL.to_string(),
                MODEL_TINY_EN_SHA256,
                MODEL_TINY_EN_SIZE,
            ),
            Model::BaseEn => (MODEL_NAME, MODEL_URL.to_string(), MODEL_SHA256, MODEL_SIZE),
            Model::SmallEn => (
                MODEL_SMALL_EN_NAME,
                MODEL_SMALL_EN_URL.to_string(),
                MODEL_SMALL_EN_SHA256,
                MODEL_SMALL_EN_SIZE,
            ),
        }
    }
}

/// Where the sidecar lives under `~/.omnix`, laid out as the browser's
/// `<home>/browser/sidecar` is. A build's zip and a model's weights are
/// looked up by value (`zip_for`/`model_path`), since two builds and two
/// more models can all sit under the same root at once.
pub struct Paths {
    pub root: PathBuf,
}

impl Paths {
    pub fn new(home: &Path) -> Paths {
        Paths {
            root: home.join("dictation").join("whisper"),
        }
    }

    pub fn zip_for(&self, build: Build) -> PathBuf {
        self.root.join(build.asset().0)
    }

    /// The binary `tar` unpacks the zip's own `Release/` folder into,
    /// alongside every DLL it needs beside it to start (the CPU build's
    /// `ggml*.dll`, or the CUDA build's `ggml*.dll` plus the CUDA runtime
    /// DLLs its own "Copy CUDA DLLs" release step already bundled in).
    pub fn extracted(&self) -> PathBuf {
        self.root.join("Release")
    }

    pub fn server_exe(&self) -> PathBuf {
        self.extracted().join("whisper-server.exe")
    }

    pub fn model_path(&self, model: Model) -> PathBuf {
        self.root.join(model.asset().0)
    }
}

/// The exact command `setup dictation --download` prints and
/// `scripts/dictation-sidecar.ps1` documents for running the sidecar by
/// hand: no background service, no shell alias, just the one line.
pub fn start_command_line(paths: &Paths, model: &Path) -> String {
    format!(
        "{} -m {} --port {} --host {}",
        paths.server_exe().display(),
        model.display(),
        DEFAULT_PORT,
        DEFAULT_HOST
    )
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_encode(&hasher.finalize())
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Fetches `url`, refusing before a byte of it is ever unpacked or run if
/// its size or sha256 (case-insensitively) does not match what was pinned:
/// the pin check the tests exercise over httpmock rather than the real
/// GitHub or Hugging Face host.
pub fn download_and_verify(
    client: &Client,
    url: &str,
    expected_sha256: &str,
    expected_size: u64,
) -> Result<Vec<u8>> {
    let resp = client
        .get(url)
        .send()
        .with_context(|| format!("GET {url}"))?;
    if !resp.status().is_success() {
        bail!("{url} answered {}", resp.status());
    }
    let bytes = resp
        .bytes()
        .with_context(|| format!("read body of {url}"))?
        .to_vec();
    if bytes.len() as u64 != expected_size {
        bail!(
            "{url} downloaded {} bytes, expected {expected_size}; refusing to use it",
            bytes.len()
        );
    }
    let got = sha256_hex(&bytes);
    if !got.eq_ignore_ascii_case(expected_sha256) {
        bail!("{url} sha256 {got} does not match the pinned {expected_sha256}; refusing to use it");
    }
    Ok(bytes)
}

/// Unpacks `zip` into `dest` with the `tar` Windows has shipped since 1803
/// (bsdtar, which reads zip as well as tar); no new crate for one unzip
/// call.
pub fn extract_zip(zip: &Path, dest: &Path) -> Result<()> {
    std::fs::create_dir_all(dest).with_context(|| format!("create {}", dest.display()))?;
    let output = crate::process::command("tar")
        .arg("-xf")
        .arg(zip)
        .arg("-C")
        .arg(dest)
        .output()
        .context(
            "run `tar` to unpack the whisper sidecar; Windows 10 1803+ ships it in System32",
        )?;
    if !output.status.success() {
        bail!(
            "tar -xf {} exited {}: {}",
            zip.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

/// Byte-for-byte equivalent to `download_and_verify` for a file that may
/// already sit on disk from an earlier `install`: hashes the local copy
/// first and only fetches the URL when it is missing or does not match, so
/// switching `--model` back and forth (or re-running `--download` for the
/// same build) does not re-pull hundreds of megabytes it already verified.
fn fetch_verified(
    client: &Client,
    dest: &Path,
    url: &str,
    expected_sha256: &str,
    expected_size: u64,
) -> Result<()> {
    if let Ok(existing) = std::fs::read(dest)
        && existing.len() as u64 == expected_size
        && sha256_hex(&existing).eq_ignore_ascii_case(expected_sha256)
    {
        return Ok(());
    }
    let bytes = download_and_verify(client, url, expected_sha256, expected_size)
        .with_context(|| format!("download {url}"))?;
    std::fs::write(dest, &bytes).with_context(|| format!("write {}", dest.display()))?;
    Ok(())
}

/// `omnix setup dictation --engine whisper_server --download [--gpu] [--model <tiny.en|base.en|small.en>]`:
/// fetches the pinned zip (the CPU build by default, `--gpu` for the
/// CUDA build) and the chosen model, verifies both, unpacks the
/// zip, and reports the exact command to start the server. Never called
/// except when a user passes `--download`; `setup_dictation`
/// (apps/omnix/src/commands.rs) leaves the sidecar untouched otherwise: a
/// download is a setup step the user invokes, never automatic.
pub fn install(home: &Path, build: Build, model: Model) -> Result<String> {
    let paths = Paths::new(home);
    std::fs::create_dir_all(&paths.root)
        .with_context(|| format!("create {}", paths.root.display()))?;

    let client = Client::builder()
        .timeout(Duration::from_secs(600))
        .build()
        .context("build the download client")?;

    let (asset_name, asset_url, asset_sha256, asset_size) = build.asset();
    let zip_path = paths.zip_for(build);
    fetch_verified(&client, &zip_path, &asset_url, asset_sha256, asset_size)?;
    extract_zip(&zip_path, &paths.root)?;
    anyhow::ensure!(
        paths.server_exe().is_file(),
        "{} did not contain whisper-server.exe at {}",
        asset_name,
        paths.server_exe().display()
    );

    let (model_name, model_url, model_sha256, model_size) = model.asset();
    let model_path = paths.model_path(model);
    fetch_verified(&client, &model_path, &model_url, model_sha256, model_size)
        .with_context(|| format!("download {model_name}"))?;

    Ok(format!(
        "dictation sidecar installed under {} (build {}, model {})\nstart it with: {}",
        paths.root.display(),
        build.as_str(),
        model.as_str(),
        start_command_line(&paths, &model_path)
    ))
}

/// Whether the `Release/` folder `install` unpacked into carries the CUDA
/// build's runtime DLLs (`cudart64_*.dll`, only ever copied in by that
/// release's own "Copy CUDA DLLs" step) rather than the CPU build's plain
/// `ggml*.dll` set: a doctor row reads this instead of a marker file, since
/// both builds already leave a distinguishing trace on disk.
fn detect_build(paths: &Paths) -> Option<Build> {
    let dir = paths.extracted();
    let entries = std::fs::read_dir(&dir).ok()?;
    let has_cuda_dll = entries.filter_map(|e| e.ok()).any(|e| {
        e.file_name()
            .to_string_lossy()
            .to_lowercase()
            .starts_with("cudart64")
    });
    Some(if has_cuda_dll {
        Build::Cuda
    } else {
        Build::Cpu
    })
}

/// The doctor's dictation row (`docs/omnix.md` 4.13): whether the binary is
/// present and which build it is, and which of the three models
/// `install` writes are actually present, without ever starting the
/// server itself.
pub struct SidecarStatus {
    pub binary_present: bool,
    pub build: Option<Build>,
    pub models_present: Vec<Model>,
}

pub fn status(home: &Path) -> SidecarStatus {
    let paths = Paths::new(home);
    let binary_present = paths.server_exe().is_file();
    SidecarStatus {
        binary_present,
        build: if binary_present {
            detect_build(&paths)
        } else {
            None
        },
        models_present: ALL_MODELS
            .into_iter()
            .filter(|m| paths.model_path(*m).is_file())
            .collect(),
    }
}

/// A running `whisper-server` child, killed the moment this value drops:
/// the "job object pattern" `docs/omnix.md` 4.13 asks for stands in here as
/// Rust's own ownership (no `Command::kill_on_drop`, which is a Tokio
/// extension this crate's blocking child does not use), since a
/// `std::process::Child` this struct owns exclusively is killed in `Drop`
/// the same way a Windows job object kills every process in it when the
/// job handle closes.
#[derive(Debug)]
pub struct SidecarChild {
    child: Child,
    /// Which model file this child was started with, so a caller can print
    /// or log it without recomputing `serve`'s own default-model pick.
    pub model_path: PathBuf,
}

impl Drop for SidecarChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl SidecarChild {
    /// Whether the child has not yet exited, for a caller that only wants
    /// to notice a crash rather than own the process directly.
    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

/// Picks which installed model `serve` hands to `-m` when the caller names
/// none: `tiny.en` first (the default, the fastest of the four
/// measured cells with zero word errors), then `base.en`, then `small.en`.
fn default_installed_model(paths: &Paths) -> Option<Model> {
    [Model::TinyEn, Model::BaseEn, Model::SmallEn]
        .into_iter()
        .find(|m| paths.model_path(*m).is_file())
}

/// Starts `whisper-server` from `paths`, refusing with the setup command
/// named in the error when the binary is not installed, and waits up to
/// `timeout` for its root endpoint to answer before returning it. `model`
/// names which installed weights to load; `None` picks the first one
/// `default_installed_model` finds present.
pub fn serve(home: &Path, timeout: Duration, model: Option<Model>) -> Result<SidecarChild> {
    let paths = Paths::new(home);
    if !paths.server_exe().is_file() {
        bail!(
            "the whisper sidecar is not installed; run `omnix setup dictation --engine whisper_server --download`"
        );
    }
    let model = match model {
        Some(m) => m,
        None => default_installed_model(&paths).unwrap_or_default(),
    };
    let model_path = paths.model_path(model);
    anyhow::ensure!(
        model_path.is_file(),
        "{} is missing; run `omnix setup dictation --engine whisper_server --download --model {}`",
        model_path.display(),
        model.as_str()
    );
    let mut command = crate::process::command(paths.server_exe());
    command
        .args([
            "-m",
            &model_path.display().to_string(),
            "--port",
            &DEFAULT_PORT.to_string(),
            "--host",
            DEFAULT_HOST,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = command
        .spawn()
        .with_context(|| format!("spawn {}", paths.server_exe().display()))?;
    let mut sidecar = SidecarChild {
        child,
        model_path: model_path.clone(),
    };

    let url = format!("http://{DEFAULT_HOST}:{DEFAULT_PORT}/");
    let client = Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .context("build the reachability client")?;
    let start = Instant::now();
    loop {
        if client.get(&url).send().is_ok() {
            return Ok(sidecar);
        }
        if let Some(status) = sidecar.child.try_wait().ok().flatten() {
            bail!("whisper-server exited {status} before it answered {url}");
        }
        if start.elapsed() > timeout {
            bail!("whisper-server did not answer {url} within {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// A small line of ceremony `install`'s caller can print before a long
/// download starts, so `--download` is never silent for minutes (the CUDA
/// zip alone is well over half a gigabyte).
pub fn announce_download(paths: &Paths, build: Build, model: Model) {
    let (asset_name, _, _, asset_size) = build.asset();
    let (model_name, _, _, model_size) = model.asset();
    let mut out = std::io::stdout();
    let _ = writeln!(
        out,
        "downloading {asset_name} ({asset_size} bytes) and {model_name} ({model_size} bytes) into {}",
        paths.root.display()
    );
    let _ = out.flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::MockServer;

    #[test]
    fn sha256_hex_matches_a_known_vector() {
        // sha256("abc") is a well known test vector.
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn download_and_verify_accepts_a_matching_sha256_and_size() {
        let server = MockServer::start();
        let body = b"pretend sidecar bytes";
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/asset");
            then.status(200).body(body);
        });
        let expected = sha256_hex(body);
        let client = Client::new();
        let got = download_and_verify(&client, &server.url("/asset"), &expected, body.len() as u64)
            .unwrap();
        assert_eq!(got, body);
        mock.assert();
    }

    #[test]
    fn download_and_verify_refuses_a_wrong_sha256() {
        let server = MockServer::start();
        let body = b"pretend sidecar bytes";
        server.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/asset");
            then.status(200).body(body);
        });
        let client = Client::new();
        let err = download_and_verify(
            &client,
            &server.url("/asset"),
            "0000000000000000000000000000000000000000000000000000000000000000",
            body.len() as u64,
        )
        .unwrap_err();
        assert!(err.to_string().contains("sha256"), "{err}");
        assert!(err.to_string().contains("refusing"), "{err}");
    }

    #[test]
    fn download_and_verify_refuses_a_wrong_size_before_hashing() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/short");
            then.status(200).body(b"too short");
        });
        let client = Client::new();
        let err =
            download_and_verify(&client, &server.url("/short"), "anything", 9999).unwrap_err();
        assert!(err.to_string().contains("expected 9999"), "{err}");
    }

    #[test]
    fn status_reads_neither_file_present_from_an_empty_home() {
        let dir = std::env::temp_dir().join(format!("omnix-sidecar-status-{}", std::process::id()));
        let s = status(&dir);
        assert!(!s.binary_present);
        assert!(s.build.is_none());
        assert!(s.models_present.is_empty());
    }

    #[test]
    fn serve_refuses_when_the_binary_is_absent_and_names_the_setup_command() {
        let dir = std::env::temp_dir().join(format!("omnix-sidecar-serve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let err = serve(&dir, Duration::from_millis(50), None).unwrap_err();
        assert!(
            err.to_string()
                .contains("omnix setup dictation --engine whisper_server --download"),
            "{err}"
        );
    }

    #[test]
    fn paths_place_the_server_exe_under_the_extracted_release_folder() {
        let dir = std::env::temp_dir().join(format!("omnix-sidecar-paths-{}", std::process::id()));
        let paths = Paths::new(&dir);
        assert_eq!(
            paths.server_exe(),
            dir.join("dictation/whisper/Release/whisper-server.exe")
        );
    }

    #[test]
    fn model_parse_accepts_the_three_named_models_and_refuses_anything_else() {
        assert_eq!(Model::parse("tiny.en").unwrap(), Model::TinyEn);
        assert_eq!(Model::parse("base.en").unwrap(), Model::BaseEn);
        assert_eq!(Model::parse("small.en").unwrap(), Model::SmallEn);
        let err = Model::parse("medium.en").unwrap_err();
        assert!(
            err.to_string().contains("tiny.en, base.en, small.en"),
            "{err}"
        );
    }

    #[test]
    fn the_asset_table_names_a_distinct_file_sha256_and_size_per_build_and_model() {
        // Every asset this module can
        // fetch has a name, a size and a sha256 that are all distinct from
        // every other asset, so a copy-paste error in the table (the same
        // hash pinned twice) fails loudly here instead of at download time.
        let assets: Vec<(&str, String, &str, u64)> = vec![Build::Cpu.asset(), Build::Cuda.asset()]
            .into_iter()
            .chain(ALL_MODELS.iter().map(|m| m.asset()))
            .collect();
        let mut names: Vec<&str> = assets.iter().map(|a| a.0).collect();
        let mut sha256s: Vec<&str> = assets.iter().map(|a| a.2).collect();
        names.sort_unstable();
        names.dedup();
        sha256s.sort_unstable();
        sha256s.dedup();
        assert_eq!(
            names.len(),
            assets.len(),
            "every asset needs a distinct name"
        );
        assert_eq!(
            sha256s.len(),
            assets.len(),
            "every asset needs a distinct sha256"
        );
        for (name, _url, sha256, size) in &assets {
            assert_eq!(sha256.len(), 64, "{name}'s sha256 is not 64 hex chars");
            assert!(*size > 0, "{name}'s pinned size is zero");
        }
    }

    #[test]
    fn detect_build_reads_cuda_from_a_cudart_dll_beside_the_server_exe() {
        let dir =
            std::env::temp_dir().join(format!("omnix-sidecar-detect-build-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = Paths::new(&dir);
        std::fs::create_dir_all(paths.extracted()).unwrap();
        std::fs::write(paths.extracted().join("whisper-server.exe"), b"stub").unwrap();
        std::fs::write(paths.extracted().join("ggml.dll"), b"stub").unwrap();
        assert_eq!(detect_build(&paths), Some(Build::Cpu));
        std::fs::write(paths.extracted().join("cudart64_12.dll"), b"stub").unwrap();
        assert_eq!(detect_build(&paths), Some(Build::Cuda));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn install_skips_a_redownload_when_a_verified_copy_is_already_on_disk() {
        let server = MockServer::start();
        let body = b"pretend zip bytes";
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/already-here");
            then.status(200).body(body);
        });
        let dir = std::env::temp_dir().join(format!(
            "omnix-sidecar-fetch-verified-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("asset.bin");
        let sha256 = sha256_hex(body);
        std::fs::write(&dest, body).unwrap();
        let client = Client::new();
        fetch_verified(
            &client,
            &dest,
            &server.url("/already-here"),
            &sha256,
            body.len() as u64,
        )
        .unwrap();
        mock.assert_calls(0);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn install_redownloads_when_the_file_on_disk_does_not_match() {
        let server = MockServer::start();
        let body = b"the real bytes";
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/stale");
            then.status(200).body(body);
        });
        let dir = std::env::temp_dir().join(format!(
            "omnix-sidecar-fetch-verified-stale-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("asset.bin");
        std::fs::write(&dest, b"stale bytes").unwrap();
        let sha256 = sha256_hex(body);
        let client = Client::new();
        fetch_verified(
            &client,
            &dest,
            &server.url("/stale"),
            &sha256,
            body.len() as u64,
        )
        .unwrap();
        mock.assert_calls(1);
        assert_eq!(std::fs::read(&dest).unwrap(), body);
        std::fs::remove_dir_all(&dir).ok();
    }
}
