//! `GET /v1/models` and `GET /props`: what the served model is and what its chat
//! template can do, in the shape other OpenAI-compatible servers use.
//!
//! - `/v1/models` entries carry OpenAI's four fields, vLLM / SGLang's ModelCard
//!   (`root`, `parent`, `max_model_len`, `permission`), llama.cpp's
//!   `context_length`, `architecture` and `meta`, and Anthropic's Models API
//!   `capabilities` tree (`image_input`, `thinking`, `effort`). Unknown values are
//!   left out, never guessed.
//! - `/props` follows llama.cpp's server, with its `chat_template_caps`.
//!
//! The template facts come from rendering probe conversations, after llama.cpp's
//! `common/jinja/caps.cpp` (MIT). They describe what a request to this server can
//! use, not only what the template could render: the chat endpoint takes no tools,
//! no tool history and no earlier reasoning, and never passes a reasoning effort to
//! the template, so those flags are always false.

use crate::engine::chat::{ChatRequest, ChatTemplate, SpecialText};
use crate::gguf::{Inventory, MetadataValue};
use serde_json::{Map, Value, json};
use std::path::Path;

/// llama.cpp's `chat_template_caps` for this server (keys in llama.cpp's order).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TemplateCaps {
    pub supports_string_content: bool,
    pub supports_system_role: bool,
    pub supports_typed_content: bool,
    /// `chat_template_kwargs.enable_thinking` changes the prompt.
    pub reads_enable_thinking: bool,
}

impl TemplateCaps {
    /// llama.cpp's key set; the ones this server cannot take are false.
    pub fn to_json(&self) -> Value {
        json!({
            "reasoning_effort_levels": [],
            "reasoning_effort_rejected": [],
            "supports_object_arguments": false,
            "supports_parallel_tool_calls": false,
            "supports_preserve_reasoning": false,
            "supports_reasoning_effort": false,
            "supports_string_content": self.supports_string_content,
            "supports_system_role": self.supports_system_role,
            "supports_tool_calls": false,
            "supports_tools": false,
            "supports_typed_content": self.supports_typed_content,
        })
    }
}

/// Renders `messages` as a request would, `None` when the template (or the
/// request check in front of it) refuses.
fn render(template: &ChatTemplate, messages: Value, enable_thinking: bool) -> Option<String> {
    let Value::Array(messages) = messages else {
        return None;
    };
    template
        .render(&ChatRequest {
            messages,
            tools: Vec::new(),
            enable_thinking,
            preserve_thinking: false,
            add_generation_prompt: true,
            special_text: SpecialText::Reject,
        })
        .ok()
}

/// What `template` does with the content shapes and the thinking switch a
/// request can send.
pub fn probe(template: &ChatTemplate) -> TemplateCaps {
    const MARK: &str = "STRING_MARKER";
    let user = |content: Value| json!([{"role": "user", "content": content}]);
    let string = render(template, user(json!(MARK)), false);
    let typed = render(
        template,
        user(json!([{"type": "text", "text": MARK}])),
        false,
    );
    let system = render(
        template,
        json!([{"role": "system", "content": "System message"}, {"role": "user", "content": "User message"}]),
        false,
    );
    let turn = || user(json!("User message"));
    let (on, off) = (
        render(template, turn(), true),
        render(template, turn(), false),
    );
    TemplateCaps {
        supports_string_content: string.is_some_and(|s| s.contains(MARK)),
        // The text shows and the part list itself is not printed.
        supports_typed_content: typed
            .is_some_and(|s| s.contains(MARK) && !s.contains("\"text\"") && !s.contains("'text'")),
        supports_system_role: system.is_some_and(|s| s.contains("System message")),
        reads_enable_thinking: on.is_some() && off.is_some() && on != off,
    }
}

/// llama.cpp's `llama_vocab_type` for a GGUF `tokenizer.ggml.model` (1 SPM,
/// 2 BPE, 3 WPM, 4 UGM, 5 RWKV); `None` for a name llama.cpp does not know.
pub fn vocab_type(tokenizer_model: &str) -> Option<u32> {
    Some(match tokenizer_model {
        "no_vocab" | "none" => 0,
        "llama" => 1,
        "gpt2" | "gemma4" => 2,
        "bert" => 3,
        "t5" => 4,
        "rwkv" => 5,
        _ => return None,
    })
}

/// Everything `/v1/models` and `/props` publish about the served model.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelCard {
    pub id: String,
    /// Unix seconds when the server loaded the model.
    pub created: u64,
    /// The serving context (prompt plus output).
    pub context: usize,
    /// The model file's name, never its directories.
    pub file_name: Option<String>,
    pub n_ctx_train: Option<u64>,
    pub n_vocab: Option<u64>,
    pub vocab_type: Option<u32>,
    pub n_embd: Option<u64>,
    pub n_params: Option<u64>,
    pub size: Option<u64>,
    pub ftype: Option<u64>,
    pub chat_template: String,
    pub caps: TemplateCaps,
    /// The output parser separates the model's reasoning (Gemma 4 channels).
    pub reasoning_marks: bool,
    /// Requests take `temperature` / `top_p` / `top_k` (autoregressive models);
    /// these are their defaults.
    pub sampling: Option<crate::engine::generation::Sampling>,
}

fn unsigned(value: Option<&MetadataValue>) -> Option<u64> {
    match value? {
        MetadataValue::Unsigned(v) => Some(*v),
        MetadataValue::Signed(v) => u64::try_from(*v).ok(),
        _ => None,
    }
}

impl ModelCard {
    /// The GGUF facts of `inventory`, opened from `path`; the rest stays default.
    pub fn from_gguf(inventory: &Inventory, path: &Path, n_vocab: usize) -> Self {
        let arch = |key: &str| {
            inventory
                .architecture()
                .and_then(|a| unsigned(inventory.metadata.get(&format!("{a}.{key}"))))
                .filter(|&v| v > 0)
        };
        let tensors = &inventory.tensors;
        Self {
            file_name: path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|n| !n.is_empty()),
            n_ctx_train: arch("context_length"),
            n_vocab: (n_vocab > 0).then_some(n_vocab as u64),
            vocab_type: match inventory.metadata.get("tokenizer.ggml.model") {
                Some(MetadataValue::String(m)) => vocab_type(m),
                _ => None,
            },
            n_embd: arch("embedding_length"),
            n_params: (!tensors.is_empty()).then(|| {
                tensors
                    .iter()
                    .map(|t| t.shape.iter().product::<u64>())
                    .sum()
            }),
            size: (!tensors.is_empty()).then(|| tensors.iter().map(|t| t.size_bytes).sum()),
            ftype: unsigned(inventory.metadata.get("general.file_type")),
            ..Self::default()
        }
    }

    /// The model reasons and `enable_thinking` turns it on and off.
    fn thinking(&self) -> bool {
        self.reasoning_marks && self.caps.reads_enable_thinking
    }

    /// Anthropic's `capabilities` tree. A template with only `enable_thinking`
    /// has no effort levels, just `off` (the server's default: requests think
    /// only when they ask to).
    pub fn capabilities(&self) -> Value {
        let supported = |b: bool| json!({ "supported": b });
        let thinking = self.thinking();
        let mut effort = Map::new();
        effort.insert("supported".into(), false.into());
        for level in ["low", "medium", "high", "xhigh", "max"] {
            effort.insert(level.into(), supported(false));
        }
        effort.insert("off".into(), supported(thinking));
        if thinking {
            effort.insert("default".into(), "off".into());
        }
        json!({
            "image_input": supported(false),
            "thinking": {
                "supported": thinking,
                "types": {"enabled": supported(thinking), "adaptive": supported(thinking)},
            },
            "effort": effort,
        })
    }

    /// The one `/v1/models` entry.
    pub fn model(&self) -> Value {
        let mut meta = Map::new();
        meta.insert("n_ctx".into(), self.context.into());
        for (key, value) in [
            ("n_ctx_train", self.n_ctx_train),
            ("n_vocab", self.n_vocab),
            ("vocab_type", self.vocab_type.map(u64::from)),
            ("n_embd", self.n_embd),
            ("n_params", self.n_params),
            ("size", self.size),
            ("ftype", self.ftype),
        ] {
            if let Some(value) = value {
                meta.insert(key.into(), value.into());
            }
        }
        json!({
            "id": self.id,
            "object": "model",
            "created": self.created,
            "owned_by": "power-cpu-llm",
            "capabilities": self.capabilities(),
            "max_model_len": self.context,
            "context_length": self.context,
            "root": self.file_name.clone().unwrap_or_else(|| self.id.clone()),
            "parent": null,
            "permission": [{
                "id": format!("modelperm-{}", self.id),
                "object": "model_permission",
                "created": self.created,
                "allow_create_engine": false,
                "allow_sampling": true,
                "allow_logprobs": false,
                "allow_search_indices": false,
                "allow_view": true,
                "allow_fine_tuning": false,
                "organization": "*",
                "group": null,
                "is_blocking": false,
            }],
            "architecture": {"input_modalities": ["text"], "output_modalities": ["text"]},
            "meta": meta,
        })
    }

    /// llama.cpp's `/props`. One generation runs at a time: one slot.
    pub fn props(&self) -> Value {
        let mut settings = json!({ "n_ctx": self.context });
        if let Some(s) = &self.sampling {
            // No min-p and no repetition penalty: the sampler has neither.
            settings["params"] = json!({
                "temperature": s.temperature,
                "top_k": s.top_k,
                "top_p": s.top_p,
                "min_p": 0.0,
                "presence_penalty": s.presence_penalty,
                "frequency_penalty": s.frequency_penalty,
                "repeat_penalty": 1.0,
            });
        }
        json!({
            "default_generation_settings": settings,
            "total_slots": 1,
            "model_alias": self.id,
            "model_path": self.file_name.clone().unwrap_or_else(|| self.id.clone()),
            "modalities": {"vision": false, "audio": false},
            "chat_template": self.chat_template,
            "chat_template_caps": self.caps.to_json(),
            "build_info": env!("CARGO_PKG_VERSION"),
        })
    }
}

#[cfg(test)]
mod tests;
