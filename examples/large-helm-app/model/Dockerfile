# The in-chart model for the try-out and airgapped sites: llama.cpp's server with two small open
# models baked in, so a registry mirror carries everything by digest.
#   Qwen2.5-0.5B-Instruct (Apache-2.0), chat:       https://huggingface.co/Qwen/Qwen2.5-0.5B-Instruct-GGUF
#   bge-small-en-v1.5 (MIT), embeddings, 384 dims:  https://huggingface.co/CompendiumLabs/bge-small-en-v1.5-gguf
# The chart runs it twice in one pod: `serve chat` and `serve embeddings`.
# ADD --chmod=444 would also set /models to 444, preventing uid 65532 from opening the files.
FROM scratch AS dirs
WORKDIR /models

FROM ghcr.io/ggml-org/llama.cpp:server-b13119@sha256:e8da32ac2b1806db0afa27c50874d474cd8576437e452da17173991540b4dd41
COPY --from=dirs /models /models
ADD --chmod=444 --checksum=sha256:74a4da8c9fdbcd15bd1f6d01d621410d31c6fc00986f5eb687824e7b93d7a9db \
  https://huggingface.co/Qwen/Qwen2.5-0.5B-Instruct-GGUF/resolve/9217f5db79a29953eb74d5343926648285ec7e67/qwen2.5-0.5b-instruct-q4_k_m.gguf \
  /models/chat.gguf
ADD --chmod=444 --checksum=sha256:ec38e8da142596baa913124ae50550de284b6916bf59577ef2f0cb9660c2f514 \
  https://huggingface.co/CompendiumLabs/bge-small-en-v1.5-gguf/resolve/d32f8c040ea3b516330eeb75b72bcc2d3a780ab7/bge-small-en-v1.5-q8_0.gguf \
  /models/embeddings.gguf
COPY --chmod=555 serve /usr/local/bin/serve
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/serve"]
CMD ["chat"]
