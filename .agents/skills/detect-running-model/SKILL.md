---
name: detect-running-model
description: Detect and verify the running LLM model via llama-swap and llama.cpp APIs. Derives model name from GGUF filename and cross-references metadata.
---

# detect-running-model

Detect which model is running via llama-swap (orchestrator, port 8080) and llama-server (upstream, port 5802). Derive canonical model name from GGUF filename, verify with metadata.

## Usage

Use this skill when you need to identify the currently running LLM model. Make API calls to llama-swap (/running) and upstream llama-server (/v1/models) to get the full model card with GGUF metadata.

## Steps

1. **Health check** - GET http://localhost:8080/health returns OK if llama-swap is running

2. **Get current model** - GET http://localhost:8080/running returns the running model id and proxy URL

3. **Get full model card** - GET http://localhost:5802/v1/models returns GGUF filename + metadata (n_params, n_ctx, ftype, size)

4. **Derive model name** - Strip prefix/suffix from GGUF filename (e.g., Huihui-Qwen3.6-35B-A3B-abliterated-ggml-model-Q4_K.gguf -> Qwen3.6-35B)

5. **Verify with metadata** - Cross-reference n_params (35.5B -> 35B), n_ctx (131072 -> 128k), ftype (Q4_K - Medium -> Q4_K)
