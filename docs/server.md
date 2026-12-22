# OpenAI-compatible HTTP server

`power-cpu-llm serve` loads the model, tokenizer, chat template and weights **once**, then serves OpenAI-style chat completions over HTTP/1.1. Code: `src/server` (axum + tokio) and `src/cli/serve.rs`.

```sh
numactl --physcpubind=0-79 --membind=0 \
  power-cpu-llm serve models/gemma-4-26B-A4B-it-qat-UD-Q4_K_XL.gguf \
  [--bind 127.0.0.1:8080] [--model-id NAME] [--workers N] \
  [--matrix-backend power9-int8x2|power9-int8|power9-fma|portable|auto] [--prefill-backend B] \
  [--split-sockets] [--template gguf|FILE.jinja] [--queue N] [--max-context N] [--encoder-chunk N] \
  [--api-key KEY | --api-key-file FILE]
```

`numactl` chooses the CPUs and memory node; the engine pins its workers inside that set. On a two-socket machine, `--membind` keeps the weights local to the socket that runs them.

| Option | Default |
|---|---|
| `--bind` | `127.0.0.1:8080` (localhost only) |
| `--model-id` | the GGUF file stem |
| `--workers` | 2 per physical core in the affinity mask. Workers beyond 2 per core join prompt attention only. |
| `--matrix-backend` | `power9-int8x2` when available, else `auto` ([backends.md](backends.md)) |
| `--prefill-backend` | none: a different backend for multi-token prompt chunks only. A single-plane prefill under a two-plane runtime is rejected. |
| `--split-sockets` | off. When the workers span two sockets, every prompt chunk of at least 64 tokens is divided between them, each socket using its own copy of the packed weights; the division adapts to the sockets' measured speed. Decode stays on the first socket. Results are identical. Run without `--membind`, so each copy is placed locally; it costs a second packed copy of the weights. |
| `--template` | `gguf`: the template stored in the model. A path to a `.jinja` file overrides it. |
| `--queue` | 4 waiting requests (at most 64) |
| `--max-context` | the model's context length (from the GGUF) |
| `--encoder-chunk` | 256 prompt tokens per encoder pass; results do not depend on it |
| `--api-key` | none: no authentication. When set, every request (including `/v1/models`) needs `Authorization: Bearer KEY`, as OpenAI clients send it; otherwise 401 with code `invalid_api_key`. |
| `--api-key-file` | as `--api-key`, the key read from the file's first line (keeps it out of the process list) |

Startup prints the resolved backend, the worker CPUs and the context limit.

## Endpoints

- `GET /v1/models`: one model. OpenAI's `id`, `object`, `created` (load time), `owned_by` (`power-cpu-llm`); vLLM / SGLang's `max_model_len`, `root` (the GGUF file name), `parent` (`null`) and `permission`; llama.cpp's `context_length`, `architecture` (`input_modalities` `["text"]`) and `meta` (`n_ctx`, `n_ctx_train`, `n_vocab`, `vocab_type`, `n_embd`, `n_params`, `size`, `ftype`, each left out when the GGUF does not say); and Anthropic's Models API `capabilities`:
  - `image_input.supported`: false (text only);
  - `thinking.supported` and `thinking.types.{enabled,adaptive}.supported`: the chat template reads `enable_thinking` and the output parser separates the reasoning (Gemma 4);
  - `effort`: `supported` false and `low` ... `max` unsupported (the template has no effort levels); `off` supported, and `default: "off"`, when thinking can be switched.
- `GET /props`: llama.cpp's fields: `default_generation_settings` (`n_ctx`, and the sampling defaults for Gemma 4), `total_slots` (1), `model_alias`, `model_path` (the file name), `modalities`, `chat_template`, `build_info` and `chat_template_caps`. The caps come from rendering llama.cpp's probe conversations with the chat template (string and typed content, system role); the flags for tools, tool calls, preserved reasoning and reasoning effort are false because requests here cannot use them.
- `POST /v1/chat/completions`, below.
- Anything else: 404 in the OpenAI error shape.

### Request fields

A field set to `null` counts as absent, and unknown fields are ignored, as with OpenAI. Only what the engine cannot do is a 400.

| Field | Handling |
|---|---|
| `messages` | required; roles `system` (first message only), `developer` (rendered as `system`), `user`, `assistant`; `content` a string, `null` or text parts. Other message fields (`name`, `refusal`, `reasoning_content`, a part's `cache_control`, an empty `tool_calls`) are dropped. |
| `model` | optional; must equal the served model id |
| `max_completion_tokens` / `max_tokens` | optional, positive (default 256); with both, `max_completion_tokens` wins |
| `temperature`, `top_p`, `top_k` | Gemma 4 only: `temperature` in [0, 2], `top_p` in (0, 1], `top_k` ≥ 0 (default: the model's 1.0 / 0.95 / 64). DiffusionGemma rejects them: its sampler has its own temperature schedule. |
| `presence_penalty`, `frequency_penalty` | in [-2, 2], default 0; Gemma 4 applies them to the logits over the tokens generated so far (OpenAI's definition). DiffusionGemma accepts only 0. |
| `stop` | a string or up to 4 strings, matched in the content (not the reasoning); generation ends there with `finish_reason: "stop"`, and the stop text is not returned. Streaming holds back text that could be the start of a stop sequence. |
| `seed` | optional unsigned integer (default 7) |
| `stream` | optional boolean |
| `stream_options` | `include_usage: true` (with `stream`): every chunk has `"usage": null`, and a last chunk with `choices: []` carries `usage` before `[DONE]`. `include_obfuscation` is ignored. |
| `include_reasoning` | optional boolean (default false): also return the thought channel as `reasoning_content` |
| `n` | only `1` |
| `logprobs`, `top_logprobs` | only `false` / `0` |
| `logit_bias` | only `{}` |
| `response_format` | only `{"type": "text"}` |
| `tools`, `functions`, `tool_choice`, `function_call` | only empty lists and `"none"` / `"auto"` (no tool calling) |
| `chat_template_kwargs` | `enable_thinking`, `preserve_thinking` |
| `reasoning_effort` | optional string: `none`, `minimal` and `off` turn thinking off, any other value on (the template has no effort levels). `chat_template_kwargs.enable_thinking` wins over it. |
| `user`, `metadata`, `store`, `service_tier`, `parallel_tool_calls`, `prediction`, `modalities` | accepted and ignored |
| `audio`, image parts, tool messages and tool calls | **400 `invalid_request`** |

### Responses

- **Non-streaming:** `chat.completion` with `id` (`chatcmpl-N`), `created`, `model`, `choices[0].message.{role, content[, reasoning_content]}`, `finish_reason` (`stop` or `length`) and `usage` (`prompt_tokens`, `completion_tokens`, `total_tokens`).
- **Streaming (SSE):** a `chat.completion.chunk` per token (Gemma 4) or per committed canvas (DiffusionGemma; drafts are never sent), then a final chunk with `finish_reason`, with `stream_options.include_usage` a chunk with `choices: []` and `usage`, then `data: [DONE]`. A keep-alive comment is sent every 10 s.
- **Errors:** `{"error": {"message", "type", "param", "code"}}`. Partial content is never presented as a choice.

| Situation | Status | Code |
|---|---|---|
| prompt plus requested output exceeds the context limit (DiffusionGemma rounds the output up to whole 256-token canvases) | 400, before any model work | `context_length_exceeded` |
| invalid or unsupported request | 400 | `invalid_request` |
| queue full | 503 | `queue_full` |
| generation failure, or malformed model output | 500 | `generation_failed` |

## Scheduling

- **One generation at a time** runs on a dedicated thread; concurrent requests are not batched. HTTP runs on a small tokio runtime and never blocks on model work.
- **Queue:** waiting requests are bounded by `--queue`; excess requests get 503 at once.
- **Cancellation:** a closed connection or dropped stream is detected within 100 ms, and the generation stops at the next token or denoising step.

## Tests

`cargo test server::` covers the models list and `/props` (including the probe of the Gemma 4 template), every rejected field and role, the bounded queue, the context error without execution, the JSON and SSE shapes, cancellation on a dropped stream and TCP disconnect detection. Real generation is covered by the engine's tests and by `tools/acceptance-server.py` ([validation.md](validation.md#4-behaviour-tools)).
