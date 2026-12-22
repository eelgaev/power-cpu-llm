use super::*;
use crate::gguf::TensorInfo;
use std::collections::BTreeMap;

const UNSLOTH_GGUF_SOURCE: &str = include_str!("../../../fixtures/chat/gemma4_unsloth_gguf.jinja");

fn template(source: &str) -> ChatTemplate {
    ChatTemplate::with_tokens(
        source,
        vec![
            ("bos_token", "<bos>".into()),
            ("eos_token", "<eos>".into()),
            ("unk_token", "<unk>".into()),
            ("pad_token", "<pad>".into()),
        ],
        vec!["<|turn>".into(), "<turn|>".into()],
    )
    .unwrap()
}

/// The Gemma 4 card as the server builds it.
fn gemma_card() -> ModelCard {
    ModelCard {
        id: "unsloth/gemma-4-26B-A4B-it-qat".into(),
        created: 1_700_000_000,
        context: 262144,
        file_name: Some("gemma-4-26B-A4B-it-qat-UD-Q4_K_XL.gguf".into()),
        n_ctx_train: Some(262144),
        n_vocab: Some(262144),
        vocab_type: Some(2),
        n_embd: Some(2816),
        n_params: Some(25_000_000_000),
        size: Some(16_000_000_000),
        ftype: Some(15),
        chat_template: "{{ messages }}".into(),
        caps: probe(&template(UNSLOTH_GGUF_SOURCE)),
        reasoning_marks: true,
        sampling: Some(crate::engine::generation::Sampling::default()),
    }
}

#[test]
fn gemma4_template_has_only_enable_thinking() {
    assert_eq!(
        probe(&template(UNSLOTH_GGUF_SOURCE)),
        TemplateCaps {
            supports_string_content: true,
            supports_system_role: true,
            supports_typed_content: true,
            reads_enable_thinking: true,
        }
    );
}

#[test]
fn a_template_without_the_switch_or_a_system_turn() {
    let caps = probe(&template(
        "{% for m in messages %}{% if m.role == 'user' %}{{ m.content }}{% endif %}{% endfor %}",
    ));
    assert!(caps.supports_string_content);
    assert!(!caps.supports_system_role);
    // The part list is printed, not its text.
    assert!(!caps.supports_typed_content);
    assert!(!caps.reads_enable_thinking);
    let card = ModelCard {
        caps,
        reasoning_marks: true,
        ..gemma_card()
    };
    let c = card.capabilities();
    assert_eq!(c["thinking"]["supported"], false);
    assert_eq!(c["effort"]["off"], json!({"supported": false}));
    assert!(c["effort"].get("default").is_none());
}

/// Field for field Legion's entry for a Gemma 4 template (enable_thinking only,
/// no images); `allow_logprobs` is false because the server rejects `logprobs`.
#[test]
fn every_models_field() {
    assert_eq!(
        gemma_card().model(),
        json!({
            "id": "unsloth/gemma-4-26B-A4B-it-qat",
            "object": "model",
            "created": 1_700_000_000u64,
            "owned_by": "power-cpu-llm",
            "capabilities": {
                "image_input": {"supported": false},
                "thinking": {
                    "supported": true,
                    "types": {"enabled": {"supported": true}, "adaptive": {"supported": true}}
                },
                "effort": {
                    "supported": false,
                    "low": {"supported": false},
                    "medium": {"supported": false},
                    "high": {"supported": false},
                    "xhigh": {"supported": false},
                    "max": {"supported": false},
                    "off": {"supported": true},
                    "default": "off"
                }
            },
            "max_model_len": 262144,
            "context_length": 262144,
            "root": "gemma-4-26B-A4B-it-qat-UD-Q4_K_XL.gguf",
            "parent": null,
            "permission": [{
                "id": "modelperm-unsloth/gemma-4-26B-A4B-it-qat",
                "object": "model_permission",
                "created": 1_700_000_000u64,
                "allow_create_engine": false,
                "allow_sampling": true,
                "allow_logprobs": false,
                "allow_search_indices": false,
                "allow_view": true,
                "allow_fine_tuning": false,
                "organization": "*",
                "group": null,
                "is_blocking": false
            }],
            "architecture": {"input_modalities": ["text"], "output_modalities": ["text"]},
            "meta": {
                "n_ctx": 262144,
                "n_ctx_train": 262144,
                "n_vocab": 262144,
                "vocab_type": 2,
                "n_embd": 2816,
                "n_params": 25_000_000_000u64,
                "size": 16_000_000_000u64,
                "ftype": 15
            }
        })
    );
}

#[test]
fn unknown_meta_is_left_out() {
    let card = ModelCard {
        id: "m".into(),
        context: 8,
        ..Default::default()
    };
    let v = card.model();
    assert_eq!(v["meta"], json!({"n_ctx": 8}));
    assert_eq!(v["root"], "m");
    let p = card.props();
    assert_eq!(p["model_path"], "m");
    assert_eq!(p["default_generation_settings"], json!({"n_ctx": 8}));
}

#[test]
fn props_follow_llama_cpp() {
    let p = gemma_card().props();
    let keys: Vec<&str> = p.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "default_generation_settings",
            "total_slots",
            "model_alias",
            "model_path",
            "modalities",
            "chat_template",
            "chat_template_caps",
            "build_info"
        ]
    );
    assert_eq!(
        p["default_generation_settings"]["params"],
        json!({
            "temperature": 1.0, "top_k": 64, "top_p": 0.95f32, "min_p": 0.0,
            "presence_penalty": 0.0, "frequency_penalty": 0.0, "repeat_penalty": 1.0
        })
    );
    assert_eq!(p["total_slots"], 1);
    assert_eq!(p["modalities"], json!({"vision": false, "audio": false}));
    assert_eq!(
        p["chat_template_caps"],
        json!({
            "reasoning_effort_levels": [],
            "reasoning_effort_rejected": [],
            "supports_object_arguments": false,
            "supports_parallel_tool_calls": false,
            "supports_preserve_reasoning": false,
            "supports_reasoning_effort": false,
            "supports_string_content": true,
            "supports_system_role": true,
            "supports_tool_calls": false,
            "supports_tools": false,
            "supports_typed_content": true
        })
    );
}

#[test]
fn gguf_facts() {
    let mut metadata = BTreeMap::new();
    metadata.insert(
        "general.architecture".into(),
        MetadataValue::String("gemma4".into()),
    );
    metadata.insert(
        "gemma4.context_length".into(),
        MetadataValue::Unsigned(4096),
    );
    metadata.insert("gemma4.embedding_length".into(), MetadataValue::Signed(64));
    metadata.insert("general.file_type".into(), MetadataValue::Unsigned(15));
    metadata.insert(
        "tokenizer.ggml.model".into(),
        MetadataValue::String("gemma4".into()),
    );
    let tensor = |shape: [u64; 4], size_bytes| TensorInfo {
        name: "t".into(),
        type_id: 0,
        type_name: "F32".into(),
        shape,
        file_offset: 0,
        size_bytes,
    };
    let inventory = Inventory {
        version: 3,
        alignment: 32,
        data_offset: 0,
        file_size: 0,
        metadata,
        tensors: vec![tensor([4, 2, 1, 1], 32), tensor([3, 1, 1, 1], 12)],
    };
    let card = ModelCard::from_gguf(&inventory, Path::new("dir/model.gguf"), 100);
    assert_eq!(card.file_name.as_deref(), Some("model.gguf"));
    assert_eq!(card.n_ctx_train, Some(4096));
    assert_eq!(card.n_embd, Some(64));
    assert_eq!(card.n_vocab, Some(100));
    assert_eq!(card.vocab_type, Some(2));
    assert_eq!(card.n_params, Some(11));
    assert_eq!(card.size, Some(44));
    assert_eq!(card.ftype, Some(15));
    assert_eq!(vocab_type("llama"), Some(1));
    assert_eq!(vocab_type("unknown"), None);
}
