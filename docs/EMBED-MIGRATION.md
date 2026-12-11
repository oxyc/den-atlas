# Embedding ownership

Atlas owns the embedding implementation in `embed/`. There is one engine, model contract, cache,
quantizer and set of HTTP handlers, built as `den-embed`: the HTTP service that Atlas's proxy calls through
`EMBED_URL` and that den-dataset's corpus jobs call. The ordinary Atlas build has no ONNX dependency.

## Build and check

```sh
cargo test --workspace

# Existing small musl/scratch Atlas image (the Dockerfile default)
docker build -t den-atlas .

# Embedding service, built from the Atlas workspace
docker build --target den-embed \
  --build-arg DEN_VERSION=$(cat VERSION) -t den-embed .
```

den-dataset keeps calling the batch HTTP API. Release 0.96.11's exact compatibility image passed
den-dataset's committed byte-exact canary on both the native homelab Intel CPU and an allowed native GitHub
Actions AMD EPYC 7763 runner. The dataset workflow now pins that immutable digest. This proves it belongs to
the existing corpus space; it does not require a corpus rebuild or vector-epoch change.

The `den-embed` image pins native ONNX Runtime 1.28.0 by archive SHA independently of the Rust `ort`
wrapper. Upgrading the wrapper to rc.15 otherwise downloads native ORT 1.31.0; release 0.96.17 failed
all seven corpus canaries on an allowed native EPYC 7763 runner despite unchanged model/tokenizer hashes.
Keep native-runtime updates separate from wrapper safety fixes and validate each resulting image.
The wrapper selects its supported `api-28` interface; no version checks are bypassed.

For an engine change, manually dispatch Atlas `ci` on the proposed branch. Its optional candidate
artifact names the immutable image to pass to den-dataset's `embed image parity` workflow before merging.
After release, validate the exact released digest again before changing the dataset pin or live service.

The service deployment is a separate operation in the den repository. Keep its unattended
update hold, verify the Atlas release signature and exact digest, then explicitly update and run the same
canary against the live service. The standalone repository is already archived after that switch was verified.
Future service updates still require the same gates.

The Debian-based `den-embed` target is built, probed, scanned, signed and published by the Atlas release. The
model/ORT build needs glibc and cannot use Atlas's Alpine/scratch image. The Rust and Debian bases are
digest-pinned and Dependabot owns their refresh. Query and corpus paths must use the same `MAX_TOKENS`
(currently 1024); changing it requires a new vector epoch and complete corpus rebuild.
