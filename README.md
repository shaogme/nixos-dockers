# NixOS Container Images

[![Docker Publish](https://github.com/shaogme/nixos-dockers/actions/workflows/docker-publish.yml/badge.svg)](https://github.com/shaogme/nixos-dockers/actions/workflows/docker-publish.yml)
[![Auto Update Npins](https://github.com/shaogme/nixos-dockers/actions/workflows/auto-update-npins.yml/badge.svg)](https://github.com/shaogme/nixos-dockers/actions/workflows/auto-update-npins.yml)

This repository builds two multi-architecture container images with Nix:

| Image | Role | Contents |
| --- | --- | --- |
| `ghcr.io/shaogme/nixos-dockers/base` | Runtime | Nix, `container-init`, `dev-env` (`dev` shortcut), Bash, core shell utilities, and FHS compatibility libraries |
| `ghcr.io/shaogme/nixos-dockers/podman` | Engine | Rootless Podman service, its OCI runtime, network helpers, and storage support |

The `base` image is a small NixOS userspace for derived runtime images. It does not
install language toolchains, general developer CLIs, SSH, or the `npins` executable.
The repository still uses npins to lock nixpkgs for reproducible image builds.

## Runtime image

The runtime image includes a non-root `dev` identity, a writable `/workspace`, Nix
profile directories, the NixOS package database, and the `container-init` / `dev-env`
handoff. Its entrypoint is `/usr/bin/container-init run --`; the runtime resolves the
workspace identity, prepares the home directory, and starts the configured command
with a materialized environment.

```bash
docker run --rm -it \
  -v "$PWD:/workspace" \
  ghcr.io/shaogme/nixos-dockers/base:latest \
  /bin/bash
```

Derived images can add only the tools they need with Nix and supply trusted profiles
under `/etc/dev-env/profiles.d`:

```dockerfile
FROM ghcr.io/shaogme/nixos-dockers/base:latest

RUN nix profile add nixpkgs#git nixpkgs#ripgrep
COPY dev-env.toml /etc/dev-env/profiles.d/50-project.toml
```

`container-init` handles container identity, directories, symlinks, and process
handoff. `dev-env` reads the environment profile and applies its declared provider
configuration. Their DSLs are separate even when both namespaces appear in the same
profile file. See the [`dev-env` guide](dev-env/README.md) and
[`container-init` guide](container-init/README.md).

For an explicit shell inside an already running container, use `dev shell`; `/bin/bash`
and `/usr/bin/bash` remain ordinary Bash executables and do not request a materialized
development environment when called directly:

```bash
docker exec --user dev -it <container> dev shell
```

## Podman engine image

The Podman image is an infrastructure service. It does not contain Nix,
`container-init`, or `dev-env`; it serves the Podman API through
`/run/podman/podman.sock` and stores layers under `/var/lib/containers`. Use the
provided [Compose example](images/podman/docker-compose.yml) to share the Unix socket
and data volume with a client container. The service does not listen on TCP.

The engine uses `fuse-overlayfs` and a private cgroup namespace. It is tested under
rootful Docker and rootless Podman, with the configured namespace capabilities and
device mounts; it does not use privileged mode. The outer runtime must provide cgroup
v2. Registry TLS uses the image's CA bundle.

## Tags

CI publishes `latest` and a version/date tag derived from Nix image metadata, such as
`5.8.7-2026.11.30`. It publishes amd64 and arm64 images and creates a multi-architecture
manifest for each tag.

## Build and test

Run these commands from this directory:

```bash
# Evaluate image metadata
nix-instantiate --eval --strict images/base/image.nix -A base.imageVersion
nix-instantiate --eval --strict images/podman/image.nix -A podman.imageVersion

# Build image archives
nix-build images/base/image.nix -A base
nix-build images/podman/image.nix -A podman
```

The QEMU launcher runs checks in NixOS guests with Docker or Podman installed:

```bash
bash scripts/qemu-test.sh workspace
bash scripts/qemu-test.sh crates --runtime rootful-docker
bash scripts/qemu-test.sh crates --runtime rootless-podman
bash scripts/qemu-test.sh base
bash scripts/qemu-test.sh podman --runtime rootful-docker
bash scripts/qemu-test.sh podman --runtime rootless-podman
bash scripts/qemu-test.sh nixos-reaper
```

`workspace` checks the Rust workspace with the guest's Rust 1.88 toolchain. `base`
builds the runtime image in the guest and checks its package boundary, metadata,
identity handling, profile, and handoff. `podman` keeps its engine integration test
under both outer runtimes. Set `QEMU_TEST_ARTIFACTS` to choose the log directory.

## Repository layout

```text
.
├── images/
│   ├── base/       # Base runtime image and its nixpkgs pin
│   └── podman/     # Podman engine image, pin, Compose example, and tests
├── modules/
│   ├── core/       # Image builder, system files, environment, and runtime profile
│   └── profiles/   # Base runtime and Podman engine profiles
├── tests/          # Static checks, image fixture, and NixOS VM test
├── scripts/        # QEMU host and guest test launchers
└── update-npins.sh # Updates the base and Podman nixpkgs pins
```

The base image sets `NIX_PATH` to its pinned nixpkgs, `NIX_SSL_CERT_FILE` to the
bundled CA certificates, and `NIX_LD_LIBRARY_PATH` for FHS binary compatibility.
Its `PATH` contains the Nix profile and basic runtime directories.

## License

[MIT](LICENSE) © [shaogme](https://github.com/shaogme)
