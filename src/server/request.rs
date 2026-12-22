use crate::engine::{chat::ChatRequest, generation::GenerationConfig};
use crate::server::ApiError;
use serde_json::{Map, Value, json};

pub struct ChatInput {
    pub chat: ChatRequest,
    pub config: GenerationConfig,
    pub stream: bool,
    /// `stream_options.include_usage`: a final `choices: []` chunk carries
    /// `usage`, and every other chunk has `"usage": null`.
    pub include_usage: bool,
    pub include_reasoning: bool,
    /// `stop` sequences, matched in the content (not the reasoning).
    pub stop: Vec<String>,
}

/// Fields accepted for compatibility and ignored: they change nothing a
/// single-user CPU engine does (`parallel_tool_calls` only matters with
/// tools, which are rejected when present).
const IGNORED: [&str; 7] = [
    "user",
    "metadata",
    "store",
    "service_tier",
    "parallel_tool_calls",
    "prediction",
    "modalities",
];

impl ChatInput {
    /// Parses an OpenAI chat-completions body. Unknown fields are ignored and a
    /// `null` value means the field is absent, as with OpenAI; only what the
    /// engine cannot do (n > 1, logprobs, tools, non-text output formats,
    /// non-text message parts, tool messages) is a 400.
    /// `sampling`: the served model is autoregressive, so `temperature`,
    /// `top_p`, `top_k` and the penalties are honoured (diffusion models reject
    /// non-default values).
    pub fn parse(body: Value, model: &str, sampling: bool) -> Result<Self, ApiError> {
        let Value::Object(mut body) = body else {
            return Err(ApiError::invalid("body must be an object", "body"));
        };
        body.retain(|key, value| !value.is_null() && !IGNORED.contains(&key.as_str()));
        let object = &body;
        if !sampling
            && let Some(key) = ["temperature", "top_p", "top_k"]
                .into_iter()
                .find(|key| object.contains_key(*key))
        {
            return Err(ApiError::invalid(
                format!("{key} is not supported by diffusion models"),
                key,
            ));
        }
        let mut sampler = crate::engine::generation::Sampling::default();
        if let Some(value) = object.get("temperature") {
            sampler.temperature = value
                .as_f64()
                .filter(|t| (0.0..=2.0).contains(t))
                .ok_or_else(|| ApiError::invalid("temperature must be in [0, 2]", "temperature"))?
                as f32;
        }
        if let Some(value) = object.get("top_p") {
            sampler.top_p = value
                .as_f64()
                .filter(|p| *p > 0.0 && *p <= 1.0)
                .ok_or_else(|| ApiError::invalid("top_p must be in (0, 1]", "top_p"))?
                as f32;
        }
        if let Some(value) = object.get("top_k") {
            sampler.top_k = usize::try_from(value.as_u64().ok_or_else(|| {
                ApiError::invalid("top_k must be a non-negative integer", "top_k")
            })?)
            .map_err(|_| ApiError::invalid("top_k overflow", "top_k"))?;
        }
        for key in ["presence_penalty", "frequency_penalty"] {
            let Some(value) = object.get(key) else {
                continue;
            };
            let penalty = value
                .as_f64()
                .filter(|p| (-2.0..=2.0).contains(p))
                .ok_or_else(|| ApiError::invalid(format!("{key} must be in [-2, 2]"), key))?
                as f32;
            if penalty != 0.0 && !sampling {
                return Err(ApiError::invalid(
                    format!("{key} is not supported by diffusion models"),
                    key,
                ));
            }
            if key == "presence_penalty" {
                sampler.presence_penalty = penalty;
            } else {
                sampler.frequency_penalty = penalty;
            }
        }
        if let Some(value) = object.get("model")
            && value.as_str() != Some(model)
        {
            return Err(ApiError::invalid("unknown model", "model"));
        }
        unsupported(object)?;
        // Both limits set: `max_completion_tokens` wins (as in Legion).
        let limit = object
            .get("max_completion_tokens")
            .or_else(|| object.get("max_tokens"));
        let max_new_tokens = match limit {
            Some(value) => usize::try_from(value.as_u64().ok_or_else(|| {
                ApiError::invalid(
                    "token limit must be a positive integer",
                    "max_completion_tokens",
                )
            })?)
            .map_err(|_| ApiError::invalid("token limit overflow", "max_completion_tokens"))?,
            None => 256,
        };
        if max_new_tokens == 0 {
            return Err(ApiError::invalid(
                "token limit must be positive",
                "max_completion_tokens",
            ));
        }
        let seed = match object.get("seed") {
            Some(value) => value
                .as_u64()
                .ok_or_else(|| ApiError::invalid("seed must be an unsigned integer", "seed"))?,
            None => 7,
        };
        let boolean = |key: &str| match object.get(key) {
            Some(value) => value
                .as_bool()
                .ok_or_else(|| ApiError::invalid("must be a boolean", key)),
            None => Ok(false),
        };
        let messages = messages(object)?;
        let stop = stop(object)?;
        let stream = boolean("stream")?;
        let include_usage = stream_options(object)?;
        let include_reasoning = boolean("include_reasoning")?;
        // The template sees only what the checks above admitted.
        body.insert("messages".into(), Value::Array(messages));
        for key in ["tools", "tool_choice", "functions", "function_call"] {
            body.remove(key);
        }
        let object = &body;
        let mut chat = ChatRequest::from_openai_json(&Value::Object(body.clone()))
            .map_err(|error| ApiError::invalid(error.to_string(), "messages"))?;
        // `reasoning_effort` as Legion takes it for templates with only
        // `enable_thinking` (no effort levels): `none`, `minimal` and `off` turn
        // thinking off, any other level on. `chat_template_kwargs.enable_thinking`
        // wins over it.
        match object.get("reasoning_effort") {
            None | Some(Value::Null) => {}
            Some(Value::String(effort)) => {
                let kwarg = object
                    .get("chat_template_kwargs")
                    .and_then(|kwargs| kwargs.get("enable_thinking"))
                    .is_some_and(|value| !value.is_null());
                if !kwarg {
                    chat.enable_thinking = !matches!(effort.as_str(), "none" | "minimal" | "off");
                }
            }
            Some(_) => {
                return Err(ApiError::invalid(
                    "reasoning_effort must be a string",
                    "reasoning_effort",
                ));
            }
        }
        Ok(Self {
            chat,
            config: GenerationConfig {
                max_new_tokens,
                seed,
                sampling: sampler,
                ..Default::default()
            },
            stream,
            include_usage,
            include_reasoning,
            stop,
        })
    }
}

/// The 400s for what the engine cannot do; neutral values (`n: 1`,
/// `logprobs: false`, empty `tools` or `logit_bias`, a `text` response format,
/// `tool_choice: "none"`/`"auto"` without tools) pass.
fn unsupported(object: &Map<String, Value>) -> Result<(), ApiError> {
    if object
        .get("n")
        .is_some_and(|value| value.as_u64() != Some(1))
    {
        return Err(ApiError::invalid("only n=1 is supported", "n"));
    }
    if object
        .get("logprobs")
        .is_some_and(|value| value != &Value::Bool(false))
    {
        return Err(ApiError::invalid("logprobs are not supported", "logprobs"));
    }
    if object
        .get("top_logprobs")
        .is_some_and(|value| value.as_u64() != Some(0))
    {
        return Err(ApiError::invalid(
            "logprobs are not supported",
            "top_logprobs",
        ));
    }
    for key in ["tools", "functions"] {
        if object
            .get(key)
            .is_some_and(|value| value.as_array().is_none_or(|tools| !tools.is_empty()))
        {
            return Err(ApiError::invalid("tools are not supported", key));
        }
    }
    for key in ["tool_choice", "function_call"] {
        if object
            .get(key)
            .is_some_and(|value| !matches!(value.as_str(), Some("none" | "auto")))
        {
            return Err(ApiError::invalid("tools are not supported", key));
        }
    }
    if object
        .get("logit_bias")
        .is_some_and(|value| value.as_object().is_none_or(|bias| !bias.is_empty()))
    {
        return Err(ApiError::invalid(
            "logit_bias is not supported",
            "logit_bias",
        ));
    }
    if let Some(format) = object.get("response_format")
        && format.get("type").and_then(Value::as_str) != Some("text")
    {
        return Err(ApiError::invalid(
            "only the text response format is supported",
            "response_format",
        ));
    }
    if object.get("audio").is_some() {
        return Err(ApiError::invalid("audio output is not supported", "audio"));
    }
    Ok(())
}

/// The messages as the template gets them: `system`, `developer` (rendered as
/// `system`, as Legion does), `user` and `assistant` with string, `null` or
/// text-part content. Other message fields (`name`, `refusal`,
/// `reasoning_content`, a part's `cache_control`...) are dropped; tool calls
/// and tool results are a 400.
fn messages(object: &Map<String, Value>) -> Result<Vec<Value>, ApiError> {
    let invalid = |message: &str| ApiError::invalid(message, "messages");
    let messages = object
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("messages must be an array"))?;
    let mut out = Vec::with_capacity(messages.len());
    for message in messages {
        let message = message
            .as_object()
            .ok_or_else(|| invalid("message must be an object"))?;
        let present = |key: &str| {
            message
                .get(key)
                .is_some_and(|v| !v.is_null() && v.as_array().is_none_or(|a| !a.is_empty()))
        };
        if ["tool_calls", "tool_call_id", "function_call"]
            .into_iter()
            .any(present)
        {
            return Err(invalid("tool calls are not supported"));
        }
        let role = match message.get("role").and_then(Value::as_str) {
            Some(role @ ("system" | "user" | "assistant")) => role,
            Some("developer") => "system",
            _ => return Err(invalid("unsupported role")),
        };
        let content = match message.get("content") {
            None => Value::Null,
            Some(Value::Array(parts)) => {
                let mut text = Vec::with_capacity(parts.len());
                for part in parts {
                    match (
                        part.get("type").and_then(Value::as_str),
                        part.get("text").and_then(Value::as_str),
                    ) {
                        (Some("text"), Some(t)) => text.push(json!({"type":"text","text":t})),
                        _ => return Err(invalid("only text parts are supported")),
                    }
                }
                Value::Array(text)
            }
            Some(content) => content.clone(),
        };
        out.push(json!({"role": role, "content": content}));
    }
    Ok(out)
}

/// `stop`: a string or an array of up to 4 strings; empty strings are skipped.
fn stop(object: &Map<String, Value>) -> Result<Vec<String>, ApiError> {
    let invalid = || ApiError::invalid("stop must be a string or up to 4 strings", "stop");
    let stops = match object.get("stop") {
        None => Vec::new(),
        Some(Value::String(stop)) => vec![stop.clone()],
        Some(Value::Array(stops)) if stops.len() <= 4 => stops
            .iter()
            .map(|stop| stop.as_str().map(str::to_owned).ok_or_else(invalid))
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(invalid()),
    };
    Ok(stops.into_iter().filter(|stop| !stop.is_empty()).collect())
}

/// `stream_options.include_usage` (`include_obfuscation` and anything else in
/// it is ignored).
fn stream_options(object: &Map<String, Value>) -> Result<bool, ApiError> {
    let invalid = |message: &str| ApiError::invalid(message, "stream_options");
    match object.get("stream_options") {
        None => Ok(false),
        Some(Value::Object(options)) => match options.get("include_usage") {
            None | Some(Value::Null) => Ok(false),
            Some(Value::Bool(include)) => Ok(*include),
            Some(_) => Err(invalid("include_usage must be a boolean")),
        },
        Some(_) => Err(invalid("stream_options must be an object")),
    }
}
