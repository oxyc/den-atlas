variable "ATLAS_IMAGE" {
  default = "ghcr.io/oxyc/den-atlas"
}

variable "EMBED_IMAGE" {
  default = "ghcr.io/oxyc/den-atlas-embed"
}

variable "TAG" {
  default = "local"
}

variable "DEN_VERSION" {
  default = "0.0.0"
}

variable "GIT_REVISION" {
  default = "unknown"
}

target "common" {
  context    = "."
  dockerfile = "Dockerfile"
  platforms = ["linux/amd64"]
  args = {
    DEN_VERSION = DEN_VERSION
    GIT_REVISION = GIT_REVISION
  }
}

target "atlas" {
  inherits = ["common"]
  target   = "runtime"
  tags     = ["${ATLAS_IMAGE}:${TAG}"]
}

# The HTTP embedding service, the corpus builder's engine.
target "compat" {
  inherits = ["common"]
  target   = "den-embed"
  tags     = ["${EMBED_IMAGE}:${TAG}"]
}

group "release" {
  targets = ["atlas", "compat"]
}

group "optional" {
  targets = ["compat"]
}
