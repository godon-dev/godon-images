# Godon Images

Container images built with Nix for reproducible, isolated builds.

## Images

| Image | Language | Port | Purpose |
|-------|----------|------|---------|
| `godon-api` | Rust (Axum) | 8080 | REST API for managing systemtenders, credentials, targets, and wishes; reads of the measured map - the wirkwit (graph, curves, predictions) |
| `godon-cli` | Rust | - | CLI tool for interacting with godon-api |
| `godon-observer` | Rust (Hyper) | 8089 | Optimization observability: Prometheus metrics, trial history from Optuna storage, visualization dashboard |
| `godon-causal` | Rust (Axum) | 8091 | Coupling detection (CFAR) and uncertainty-aware response-curve characterization from probe trials; curve persistence and the causal graph artifact |
| `godon-seeder` | Rust | - | Deploys controller/systemtender scripts to Windmill |
| `godon-controller` | Rust | - | Lifecycle controller for scripts on Windmill; binary-only image, reads its job arguments through the platform API |
| `godon-robots` | Rust | - | Robot runtime — systemtender workers, reconnaissance, effectuation, strain preflights; on the platform the binary picks its component from the job path and reads its own job arguments, command-line calls also work; binary-only image |
| `godon-mcp` | Rust (Axum) | 3001 | MCP server exposing godon-api as tool interface for LLM agents |
| `godon-bench-greenhouse` | Rust (Axum) | 8090 | Multi-zone greenhouse simulation bench for engine verification |
| `godon-bench-generic` | Rust (Axum) | 8090 | Configurable synthetic coupling bench (topology, base functions, stacked noise) with ground truth |
| `godon-bench-microgrid` | Rust (Axum) | 8090 | Microgrid simulation bench (power draw, local generation, storage dispatch) |

## Structure

```
godon-images/
├── build/                           # Shared build infrastructure
│   ├── Dockerfile.nix-builder       # Isolated Nix builder container
│   └── build-container-nix.sh       # Build script (uses dockerTools.buildLayeredImage)
├── images/                          # Service images (one directory per image)
│   ├── godon-api/
│   ├── godon-cli/
│   ├── godon-observer/
│   ├── godon-causal/
│   ├── godon-seeder/
│   ├── godon-controller/
│   ├── godon-robots/
│   ├── godon-mcp/
│   ├── godon-bench-greenhouse/
│   ├── godon-bench-generic/
│   └── godon-bench-microgrid/
├── shared/                          # Shared test infrastructure
│   └── tests/                       # Windmill test stack, stub scripts, test data
```

## Building

```bash
cd images/<image-name>
../../build/build-container-nix.sh --version <version> --name <image-name>
```

## Releasing

Push a tag in the format `<image-name>-X.Y.Z` (e.g., `godon-mcp-0.0.1`). GitHub Actions workflows handle the rest — each image has a `<image>-ci.yml` for PR builds and a `<image>-release.yml` triggered by the tag, which delegates to the shared `release-image.yml` to build and push to `ghcr.io/godon-dev/<image-name>`.

## Architecture

- **Isolated Nix builds**: Each service builds in an isolated container to avoid Nix sandboxing issues
- **Reproducible containers**: Nix ensures exact same dependencies everywhere
- **Simple structure**: Focus on container building without unnecessary complexity
- **Extensible**: Easy to add new services following the same pattern

