//! A client for a local ComfyUI server (`docs/omnix.md` section 4.2): not a
//! chat provider, a generation tool. No session offers its tools to the
//! model (`docs/omnix.md` section 6 lists them as planned). `presets`
//! holds API format graphs with the node ids and inputs of workflows
//! checked by hand against a running ComfyUI.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::model::ToolSpec;
use crate::providers::local::ollama_unload;

/// Below this much free VRAM the Qwen preset is told to ask Ollama to free
/// its model first: Ollama is told `keep_alive: 0` before a render.
const QWEN_PRESET_VRAM_BYTES: u64 = 16 * 1024 * 1024 * 1024;

/// One HTTP call to `/prompt`, `/history`, `/upload/image` and `/view` on a
/// local ComfyUI server. Blocking, like every other Omnix provider: this
/// crate has no async runtime.
pub struct Client {
    base_url: String,
    client_id: String,
    http: reqwest::blocking::Client,
}

/// What `/system_stats` says about the first GPU device it reports: free
/// VRAM to decide whether Ollama must unload first, and the server version
/// to catch a Desktop build too old for a template.
pub struct SystemStats {
    pub free_vram_bytes: u64,
    pub version: String,
}

/// One generated file, named the way `/history` names it, plus the local
/// path the caller resolves it to under its own output directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub filename: String,
    pub subfolder: String,
    pub kind: String,
    pub path: PathBuf,
}

impl Client {
    pub fn new(base_url: impl Into<String>, client_id: impl Into<String>) -> Self {
        Client {
            base_url: base_url.into(),
            client_id: client_id.into(),
            http: reqwest::blocking::Client::new(),
        }
    }

    /// `GET /system_stats`: free VRAM on the first reported device and the
    /// server's own version string, used to decide whether Ollama needs to
    /// let go of the card before a render.
    pub fn system_stats(&self) -> Result<SystemStats> {
        let raw: Value = self
            .http
            .get(format!("{}/system_stats", self.base_url))
            .send()
            .context("send /system_stats")?
            .json()
            .context("parse /system_stats body")?;
        let device = raw
            .get("devices")
            .and_then(Value::as_array)
            .and_then(|d| d.first());
        let free_vram_bytes = device
            .and_then(|d| d.get("vram_free"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let version = raw
            .get("system")
            .and_then(|s| s.get("comfyui_version"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        Ok(SystemStats {
            free_vram_bytes,
            version,
        })
    }

    /// `POST /prompt`: queues the graph under this client's id, returns the
    /// `prompt_id` on success, or an error naming the failing node from
    /// `node_errors` on a validation failure.
    pub fn submit(&self, graph: &Value) -> Result<String> {
        let raw: Value = self
            .http
            .post(format!("{}/prompt", self.base_url))
            .json(&json!({"prompt": graph, "client_id": self.client_id}))
            .send()
            .context("send /prompt")?
            .json()
            .context("parse /prompt body")?;
        if let Some(id) = raw.get("prompt_id").and_then(Value::as_str) {
            return Ok(id.to_string());
        }
        if let Some(errors) = raw.get("node_errors").and_then(Value::as_object)
            && let Some((node, detail)) = errors.iter().next()
        {
            bail!("comfyui rejected node {node}: {detail}");
        }
        bail!("comfyui /prompt returned neither a prompt_id nor node_errors: {raw}");
    }

    /// Polls `GET /history/{id}` every 500ms until the entry appears with
    /// outputs or an error, bounded by `timeout`. Polling is the only path:
    /// the websocket (`/ws` and its `executed` events) is not used.
    pub fn wait(
        &self,
        prompt_id: &str,
        timeout: Duration,
        output_dir: &Path,
    ) -> Result<Vec<Output>> {
        let start = Instant::now();
        loop {
            let raw: Value = self
                .http
                .get(format!("{}/history/{prompt_id}", self.base_url))
                .send()
                .context("send /history poll")?
                .json()
                .context("parse /history body")?;
            if let Some(entry) = raw.get(prompt_id) {
                if let Some(status) = entry.get("status")
                    && status.get("status_str").and_then(Value::as_str) == Some("error")
                {
                    let message = status
                        .get("messages")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .find(|m| m.get(0).and_then(Value::as_str) == Some("execution_error"))
                        .map(|m| {
                            let detail = &m[1];
                            format!(
                                "{}: {}",
                                detail
                                    .get("node_type")
                                    .and_then(Value::as_str)
                                    .unwrap_or("?"),
                                detail
                                    .get("exception_message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("?")
                            )
                        })
                        .unwrap_or_else(|| "comfyui reported an error without a message".into());
                    bail!(message);
                }
                if let Some(outputs) = entry.get("outputs").and_then(Value::as_object) {
                    let files = collect_outputs(outputs, output_dir);
                    if !files.is_empty() {
                        return Ok(files);
                    }
                }
            }
            if start.elapsed() >= timeout {
                bail!("comfyui prompt {prompt_id} did not finish within {timeout:?}");
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// `POST /upload/image` with `overwrite=true`: multipart built by hand,
    /// since the workspace `reqwest` build has no `multipart` feature
    /// (checked `Cargo.lock`). Returns the name ComfyUI stored it under, the
    /// name a graph's `LoadImage` node names.
    pub fn upload_image(&self, path: &Path) -> Result<String> {
        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .context("image path has no file name")?
            .to_string();
        let data = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
        let boundary = "omnix-comfyui-boundary";
        let mut body = Vec::new();
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"image\"; filename=\"{filename}\"\r\n")
                .as_bytes(),
        );
        body.extend_from_slice(b"Content-Type: application/octet-stream\r\n\r\n");
        body.extend_from_slice(&data);
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            b"Content-Disposition: form-data; name=\"overwrite\"\r\n\r\ntrue\r\n",
        );
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

        let raw: Value = self
            .http
            .post(format!("{}/upload/image", self.base_url))
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .send()
            .context("send /upload/image")?
            .json()
            .context("parse /upload/image body")?;
        raw.get("name")
            .and_then(Value::as_str)
            .map(str::to_string)
            .context("upload/image response had no name")
    }

    /// `GET /view` for one output, the URL a caller fetches the bytes from.
    pub fn view_url(&self, output: &Output) -> String {
        format!(
            "{}/view?filename={}&subfolder={}&type=output",
            self.base_url, output.filename, output.subfolder
        )
    }
}

/// `/history` outputs are keyed by node id, each holding an `images` array
/// and, for a video node, a `gifs` or `videos` array; every entry has the
/// same `{filename, subfolder, type}` shape.
fn collect_outputs(outputs: &serde_json::Map<String, Value>, output_dir: &Path) -> Vec<Output> {
    let mut result = Vec::new();
    for node_out in outputs.values() {
        for (kind, key) in [("image", "images"), ("video", "videos"), ("video", "gifs")] {
            if let Some(items) = node_out.get(key).and_then(Value::as_array) {
                for item in items {
                    let filename = item
                        .get("filename")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let subfolder = item
                        .get("subfolder")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let path = output_dir.join(&subfolder).join(&filename);
                    result.push(Output {
                        filename,
                        subfolder,
                        kind: kind.to_string(),
                        path,
                    });
                }
            }
        }
    }
    result
}

pub mod presets {
    //! The graphs this crate submits, in ComfyUI's API format: node ids,
    //! class types and inputs of workflows checked by hand against a
    //! running ComfyUI.
    use serde_json::{Value, json};

    /// `image_qwen_image_2_1_t2i` without its optional prompt enhancer,
    /// matching that template's graph node for node.
    pub fn qwen21_t2i(prompt: &str, steps: u32, size: u32, seed: u64) -> Value {
        json!({
            "1": {"class_type": "UNETLoader", "inputs": {"unet_name": "qwen_image_2.1_int8_convrot.safetensors", "weight_dtype": "default"}},
            "2": {"class_type": "CLIPLoader", "inputs": {"clip_name": "qwen3vl_8b_int8_convrot.safetensors", "type": "qwen_image", "device": "default"}},
            "3": {"class_type": "VAELoader", "inputs": {"vae_name": "qwen_image_2.1_vae_bf16.safetensors"}},
            "4": {"class_type": "QwenImage21Cache", "inputs": {"model": ["1", 0], "device": "auto", "dtype": "default"}},
            "5": {"class_type": "TextEncodeQwenImage21", "inputs": {"clip": ["2", 0], "prompt": prompt, "negative_prompt": "", "resolution": 1024}},
            "6": {"class_type": "EmptyLatentImage", "inputs": {"width": size, "height": size, "batch_size": 1}},
            "7": {"class_type": "KSampler", "inputs": {
                "model": ["4", 0], "positive": ["5", 0], "negative": ["5", 1], "latent_image": ["6", 0],
                "seed": seed, "steps": steps, "cfg": 1.0, "sampler_name": "euler", "scheduler": "simple", "denoise": 1.0}},
            "8": {"class_type": "VAEDecode", "inputs": {"samples": ["7", 0], "vae": ["3", 0]}},
            "9": {"class_type": "SaveImage", "inputs": {"images": ["8", 0], "filename_prefix": "qwen_image_2.1"}},
        })
    }

    /// The reference-image edit path: a
    /// `LoadImage` feeding `TextEncodeQwenImage21` under the dotted,
    /// autogrow key `images.image_1` (bare `image_1` fails), and the
    /// encoder's third output taken as the latent so the edit keeps the
    /// reference's size instead of `EmptyLatentImage`'s square default.
    pub fn qwen21_edit(prompt: &str, image_name: &str, steps: u32, seed: u64) -> Value {
        json!({
            "1": {"class_type": "UNETLoader", "inputs": {"unet_name": "qwen_image_2.1_int8_convrot.safetensors", "weight_dtype": "default"}},
            "2": {"class_type": "CLIPLoader", "inputs": {"clip_name": "qwen3vl_8b_int8_convrot.safetensors", "type": "qwen_image", "device": "default"}},
            "3": {"class_type": "VAELoader", "inputs": {"vae_name": "qwen_image_2.1_vae_bf16.safetensors"}},
            "4": {"class_type": "QwenImage21Cache", "inputs": {"model": ["1", 0], "device": "auto", "dtype": "default"}},
            "10": {"class_type": "LoadImage", "inputs": {"image": image_name}},
            "5": {"class_type": "TextEncodeQwenImage21", "inputs": {"clip": ["2", 0], "prompt": prompt, "negative_prompt": "", "resolution": 1024, "images.image_1": ["10", 0]}},
            "7": {"class_type": "KSampler", "inputs": {
                "model": ["4", 0], "positive": ["5", 0], "negative": ["5", 1], "latent_image": ["5", 2],
                "seed": seed, "steps": steps, "cfg": 1.0, "sampler_name": "euler", "scheduler": "simple", "denoise": 1.0}},
            "8": {"class_type": "VAEDecode", "inputs": {"samples": ["7", 0], "vae": ["3", 0]}},
            "9": {"class_type": "SaveImage", "inputs": {"images": ["8", 0], "filename_prefix": "qwen_image_2.1_edit"}},
        })
    }
}

/// The two tools a model can call: what each one makes, how long it takes,
/// and what it hands back, written for a model that has never heard of
/// ComfyUI.
pub fn specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "image_generate".into(),
            description: "Generate a new image from a text description using a local image \
                model. Takes from several seconds to a few minutes, depending on the GPU. \
                Returns the local file path of the generated PNG, not the image itself; read \
                that path to see the result."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "prompt": {"type": "string", "description": "What the image should show, in plain English."},
                    "size": {"type": "integer", "minimum": 512, "maximum": 2048, "default": 1024, "description": "Square edge length in pixels."},
                    "steps": {"type": "integer", "default": 25, "description": "Sampler steps; higher is slower and slightly cleaner."},
                    "seed": {"type": "integer", "description": "Fixed seed for a reproducible result; omit for a random one."}
                },
                "required": ["prompt"]
            }),
            strict: false,
            parallel_safe: false,
        },
        ToolSpec {
            name: "image_edit".into(),
            description: "Edit an existing image on disk from a text instruction using a local \
                image model, keeping the original's size. Takes from several seconds to a few \
                minutes, depending on the GPU. Returns the local file path of the edited PNG, \
                not the image itself; read that path to see the result."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "prompt": {"type": "string", "description": "What to change, in plain English."},
                    "image_path": {"type": "string", "description": "Local path to the image to edit."},
                    "steps": {"type": "integer", "default": 25},
                    "seed": {"type": "integer"}
                },
                "required": ["prompt", "image_path"]
            }),
            strict: false,
            parallel_safe: false,
        },
    ]
}

/// Runs `name` against `args`, submitting the matching preset and waiting
/// for it to finish. `ollama` is `(base_url, model)` for the local text
/// model sharing this GPU; when set and `system_stats` reports less than
/// the preset needs, it is told to unload before the render is submitted,
/// per the VRAM handoff in `docs/omnix.md`.
pub fn call(
    client: &Client,
    name: &str,
    args: &Value,
    output_dir: &Path,
    ollama: Option<(&str, &str)>,
) -> Result<Value> {
    let prompt = args
        .get("prompt")
        .and_then(Value::as_str)
        .context("missing prompt")?;
    let steps = args.get("steps").and_then(Value::as_u64).unwrap_or(25) as u32;
    let seed = args
        .get("seed")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| Instant::now().elapsed().as_nanos() as u64);

    let graph = match name {
        "image_generate" => {
            let size = args.get("size").and_then(Value::as_u64).unwrap_or(1024) as u32;
            presets::qwen21_t2i(prompt, steps, size, seed)
        }
        "image_edit" => {
            let image_path = args
                .get("image_path")
                .and_then(Value::as_str)
                .context("missing image_path")?;
            let image_name = client.upload_image(Path::new(image_path))?;
            presets::qwen21_edit(prompt, &image_name, steps, seed)
        }
        other => bail!("comfyui has no tool named {other}"),
    };

    if let Some((base_url, model)) = ollama {
        let stats = client.system_stats()?;
        if stats.free_vram_bytes < QWEN_PRESET_VRAM_BYTES {
            ollama_unload(base_url, model)?;
        }
    }

    let start = Instant::now();
    let prompt_id = client.submit(&graph)?;
    let outputs = client.wait(&prompt_id, Duration::from_secs(300), output_dir)?;
    let output = outputs
        .first()
        .context("comfyui finished with no outputs")?;
    Ok(json!({
        "path": output.path.to_string_lossy(),
        "seconds": start.elapsed().as_secs_f64(),
        "seed": seed,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::MockServer;
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;

    #[test]
    fn submit_returns_the_prompt_id_on_success() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/prompt");
            then.status(200)
                .json_body(json!({"prompt_id": "abc123", "number": 1}));
        });
        let client = Client::new(server.base_url(), "test-client");
        let id = client.submit(&json!({})).unwrap();
        mock.assert();
        assert_eq!(id, "abc123");
    }

    #[test]
    fn submit_names_the_failing_node_from_node_errors() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/prompt");
            then.status(400).json_body(json!({
                "error": {"type": "invalid_prompt"},
                "node_errors": {"7": {"errors": [{"message": "required input missing"}]}}
            }));
        });
        let client = Client::new(server.base_url(), "test-client");
        let err = client.submit(&json!({})).unwrap_err();
        assert!(
            err.to_string().contains('7'),
            "error should name node 7: {err}"
        );
    }

    #[test]
    fn wait_returns_the_outputs_after_two_polls() {
        let server = MockServer::start();
        let count = Arc::new(Mutex::new(0u32));
        let counted = count.clone();
        let pending = server.mock(move |when, then| {
            when.method(httpmock::Method::GET)
                .path("/history/abc123")
                .is_true(move |_r| {
                    let mut c = counted.lock().unwrap();
                    *c += 1;
                    *c <= 2
                });
            then.status(200).json_body(json!({}));
        });
        let done = server.mock(move |when, then| {
            when.method(httpmock::Method::GET).path("/history/abc123");
            then.status(200).json_body(json!({
                "abc123": {
                    "status": {"status_str": "success"},
                    "outputs": {"9": {"images": [{"filename": "a.png", "subfolder": "", "type": "output"}]}}
                }
            }));
        });
        let client = Client::new(server.base_url(), "test-client");
        let out_dir = TempDir::new().unwrap();
        let outputs = client
            .wait("abc123", Duration::from_secs(5), out_dir.path())
            .unwrap();
        assert_eq!(pending.calls(), 2);
        assert!(done.calls() >= 1);
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].filename, "a.png");
        assert_eq!(outputs[0].kind, "image");
    }

    #[test]
    fn wait_raises_the_node_that_reported_the_execution_error() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/history/bad1");
            then.status(200).json_body(json!({
                "bad1": {
                    "status": {
                        "status_str": "error",
                        "messages": [["execution_error", {"node_type": "KSampler", "exception_message": "OOM"}]]
                    },
                    "outputs": {}
                }
            }));
        });
        let client = Client::new(server.base_url(), "test-client");
        let out_dir = TempDir::new().unwrap();
        let err = client
            .wait("bad1", Duration::from_secs(5), out_dir.path())
            .unwrap_err();
        assert!(err.to_string().contains("KSampler"));
        assert!(err.to_string().contains("OOM"));
    }

    #[test]
    fn upload_image_sends_multipart_with_overwrite() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/upload/image")
                .is_true(|r| {
                    let body = String::from_utf8_lossy(r.body().as_ref()).to_string();
                    body.contains("name=\"overwrite\"")
                        && body.contains("true")
                        && body.contains("filename=")
                });
            then.status(200)
                .json_body(json!({"name": "ref.png", "subfolder": "", "type": "input"}));
        });
        let out_dir = TempDir::new().unwrap();
        let img_path = out_dir.path().join("ref.png");
        std::fs::write(&img_path, b"not really a png, just bytes").unwrap();
        let client = Client::new(server.base_url(), "test-client");
        let name = client.upload_image(&img_path).unwrap();
        mock.assert();
        assert_eq!(name, "ref.png");
    }

    #[test]
    fn qwen21_t2i_serialises_the_expected_node_ids_and_inputs() {
        let graph = presets::qwen21_t2i("a fox", 25, 1024, 42);
        assert_eq!(graph["1"]["class_type"], "UNETLoader");
        assert_eq!(graph["5"]["inputs"]["prompt"], "a fox");
        assert_eq!(graph["6"]["inputs"]["width"], 1024);
        assert_eq!(graph["7"]["inputs"]["seed"], 42);
        assert_eq!(graph["7"]["inputs"]["latent_image"], json!(["6", 0]));
        assert_eq!(graph["9"]["class_type"], "SaveImage");
    }

    #[test]
    fn qwen21_edit_wires_the_reference_image_under_the_dotted_key() {
        let graph = presets::qwen21_edit("make it winter", "ref.png", 25, 7);
        assert_eq!(graph["10"]["class_type"], "LoadImage");
        assert_eq!(graph["10"]["inputs"]["image"], "ref.png");
        assert_eq!(graph["5"]["inputs"]["images.image_1"], json!(["10", 0]));
        assert_eq!(graph["7"]["inputs"]["latent_image"], json!(["5", 2]));
    }

    #[test]
    fn ollama_unload_posts_the_model_and_zero_keep_alive() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/api/generate")
                .is_true(|r| {
                    let body: Value = serde_json::from_slice(r.body().as_ref()).unwrap();
                    body["model"] == "gpt-oss:20b" && body["keep_alive"] == 0
                });
            then.status(200).json_body(json!({"done": true}));
        });
        ollama_unload(&server.base_url(), "gpt-oss:20b").unwrap();
        mock.assert();
    }

    #[test]
    fn call_refuses_an_unknown_tool_name() {
        let server = MockServer::start();
        let client = Client::new(server.base_url(), "test-client");
        let out_dir = TempDir::new().unwrap();
        let err = call(
            &client,
            "image_delete",
            &json!({"prompt": "x"}),
            out_dir.path(),
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("image_delete"));
    }
}
