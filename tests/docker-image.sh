#!/usr/bin/env bash
set -Eeuo pipefail

if [[ "${NIXOS_DOCKERS_QEMU_GUEST:-}" != 1 || "${NIXOS_DOCKERS_GUEST_RUNTIME:-}" != rootful-docker ]]; then
    echo "image fixtures must run through scripts/qemu-test.sh in the rootful Docker guest" >&2
    exit 2
fi

if [[ $# -ne 1 ]]; then
    echo "usage: $0 <image>" >&2
    exit 2
fi

image="$1"
case "$image" in
    base) ;;
    *)
        echo "unsupported image: $image" >&2
        exit 2
        ;;
esac

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
root_dir="$(cd -- "$script_dir/.." && pwd)"
image_file="$root_dir/images/$image/image.nix"
tmp_dir="$(mktemp -d "${TMPDIR:-/tmp}/nixos-dockers-image-test.XXXXXX")"
containers=()

cleanup() {
    local status=$?
    for container in "${containers[@]-}"; do
        docker rm -f "$container" >/dev/null 2>&1 || true
    done
    rm -rf -- "$tmp_dir"
    exit "$status"
}
trap cleanup EXIT

command -v docker >/dev/null
command -v nix-build >/dev/null
command -v nix-instantiate >/dev/null
command -v script >/dev/null

echo "==> validating runtime startup-timeout option"
nix-instantiate --eval --strict --json "$root_dir/tests/runtime-static.nix" >/dev/null

assert_contains() {
    local value="$1"
    local expected="$2"
    if [[ "$value" != *"$expected"* ]]; then
        echo "expected output to contain: $expected" >&2
        echo "$value" >&2
        return 1
    fi
}

wait_for_running() {
    local container="$1"
    local attempt state
    for attempt in {1..30}; do
        state="$(docker inspect --format '{{.State.Running}}' "$container" 2>/dev/null || true)"
        if [[ "$state" == true ]]; then
            return 0
        fi
        if [[ "$state" == false ]]; then
            echo "container $container exited before becoming ready" >&2
            docker logs "$container" >&2 || true
            return 1
        fi
        sleep 1
    done
    echo "timed out waiting for container $container" >&2
    docker logs "$container" >&2 || true
    return 1
}

wait_for_container_init_backend() {
    local container="$1"
    local attempt state
    for attempt in {1..30}; do
        state="$(docker inspect --format '{{.State.Running}}' "$container" 2>/dev/null || true)"
        if [[ "$state" == false ]]; then
            echo "container $container exited before the container-init backend became ready" >&2
            docker logs "$container" >&2 || true
            return 1
        fi
        if [[ "$state" == true ]] && docker exec "$container" /usr/bin/container-init status >/dev/null 2>&1; then
            return 0
        fi
        sleep 1
    done
    echo "timed out waiting for the container-init backend in $container" >&2
    docker logs "$container" >&2 || true
    return 1
}

wait_for_backend() {
    local container="$1"
    local attempt state
    for attempt in {1..30}; do
        state="$(docker inspect --format '{{.State.Running}}' "$container" 2>/dev/null || true)"
        if [[ "$state" == false ]]; then
            echo "container $container exited before the runtime backend became ready" >&2
            docker logs "$container" >&2 || true
            return 1
        fi
        if [[ "$state" == true ]] && docker exec "$container" /usr/bin/dev-env backend status >/dev/null 2>&1; then
            return 0
        fi
        sleep 1
    done
    echo "timed out waiting for the runtime backend in $container" >&2
    docker logs "$container" >&2 || true
    return 1
}

wait_for_initial_runtime() {
    local container="$1"
    local attempt status

    for attempt in {1..120}; do
        if status="$(docker exec "$container" /usr/bin/dev-env backend status --json 2>/dev/null)"; then
            if [[ "$status" == *'"initial_runtime":"running"'* ]]; then
                printf '%s\n' "$status"
                return 0
            fi
            if [[ "$status" == *'"control_plane":"failed"'* || "$status" == *'"initial_runtime":"exited"'* || "$status" == *'"initial_runtime":"failed"'* ]]; then
                break
            fi
        fi
        sleep 1
    done

    echo "initial runtime did not reach running state in $container" >&2
    docker exec "$container" /usr/bin/dev-env backend status --json >&2 || true
    return 1
}

test_loaded_image() {
    local attr="$1"
    local archive="$tmp_dir/${attr//\//_}.tar.gz"
    local plan environment handoff

    echo "==> evaluating $image#$attr"
    nix-instantiate --eval --strict "$image_file" -A "$attr.imageVersion" >/dev/null

    echo "==> building $image#$attr"
    nix-build --no-out-link "$image_file" -A "$attr" -o "$archive"

    echo "==> loading $attr:latest"
    docker load --input "$archive"

    echo "==> validating configured entrypoint"
    handoff="$(docker run --rm --env RUN_AS_ROOT=1 "$attr:latest" /bin/printf 'nixos-docker entrypoint')"
    assert_contains "$handoff" 'nixos-docker entrypoint'

    echo "==> validating base image metadata and package boundary"
    [[ "$(nix-instantiate --eval --raw "$image_file" -A role)" == runtime ]]
    [[ "$(nix-instantiate --eval --json "$image_file" -A outputs)" == '["base"]' ]]
    [[ "$(docker inspect --format '{{json .Config.Entrypoint}}' "$attr:latest")" == '["/usr/bin/container-init","run","--"]' ]]
    local exposed_ports
    exposed_ports="$(docker inspect --format '{{json .Config.ExposedPorts}}' "$attr:latest")"
    [[ "$exposed_ports" == null || "$exposed_ports" == '{}' ]]
    local base_boundary
    base_boundary="$(docker run --rm --entrypoint /bin/sh "$attr:latest" -c '
        set -eu
        command -v nix
        for tool in mise rustc rustup npins; do
            if command -v "$tool" >/dev/null 2>&1; then
                echo "unexpected base tool in PATH: $tool" >&2
                exit 1
            fi
        done
        for path in /usr/bin/rg /usr/bin/fd /usr/bin/jq /usr/bin/git /usr/bin/gh \
            /usr/bin/podman /usr/bin/newuidmap /usr/bin/newgidmap \
            /usr/local/share/mise /usr/local/share/rustup /root/.cargo \
            /data/cache/mise /data/devbox /etc/mise; do
            test ! -e "$path"
        done
        if env | grep -Eq "^(MISE_|DEVBOX_)"; then
            echo "unexpected tool-specific environment variable" >&2
            exit 1
        fi
        test -x /usr/bin/container-init
        test -x /usr/bin/dev-env
        test -x /usr/bin/dev-env-provider-worker
        test -x /bin/bash
        test -x /usr/bin/env
        test -d /workspace
        test -d /nix/var/nix/profiles/per-user
    ' )"
    assert_contains "$base_boundary" 'nix'

    echo "==> validating container-init plan"
    plan="$(docker run --rm --entrypoint /usr/bin/container-init "$attr:latest" plan --json)"
    assert_contains "$plan" '"actions"'
    assert_contains "$plan" '"handoff"'

    echo "==> validating dev-env materialization"
    # `dev-env` is a backend client in runtime images. Start the configured
    # container-init/backend handoff before querying its materialized env.
    environment="$(docker run --rm --entrypoint /usr/bin/container-init "$attr:latest" run -- /usr/bin/dev-env print --format json)"
    assert_contains "$environment" '"PATH"'
    assert_contains "$environment" '"NIX_PATH"'

    echo "==> validating runtime handoff"
    handoff="$(docker run --rm --env RUN_AS_ROOT=1 --entrypoint /usr/bin/container-init "$attr:latest" run -- /bin/printf 'nixos-docker handoff')"
    assert_contains "$handoff" 'nixos-docker handoff'

    echo "==> validating login-shell shim"
    handoff="$(docker run --rm --entrypoint /usr/bin/container-init "$attr:latest" run -- /usr/bin/dev-env-login-shell -c 'printf "nixos-docker login-shell"')"
    assert_contains "$handoff" 'nixos-docker login-shell'

    echo "==> validating non-mounted workspace default"
    handoff="$(docker run --rm --entrypoint /usr/bin/container-init "$attr:latest" run -- /bin/sh -c 'test "$HOME" = /home/dev && test "$USER" = dev && test "$LOGNAME" = dev && test "$(id -u)" = 1000 && test "$(id -g)" = 1000 && test "$(stat -c %u:%g /home/dev)" = "1000:1000" && test "$(stat -c %U /home/dev)" = dev')"
    [[ -z "$handoff" ]]

    echo "==> validating root identity handoff"
    handoff="$(docker run --rm --env RUN_AS_ROOT=1 --entrypoint /usr/bin/container-init "$attr:latest" run -- /bin/sh -c 'test "$HOME" = /root && test "$USER" = root && test "$(id -u)" = 0 && test "$(id -g)" = 0 && test "$(stat -c %u:%g /root)" = "0:0" && test "$(stat -c %U /root)" = root')"
    [[ -z "$handoff" ]]

    echo "==> validating non-root identity handoff"
    # Pick a parent ID that maps to container ID 1 in both maps. This keeps
    # the integration check valid for rootful engines and for the partially
    # mapped user namespaces used by rootless Podman.
    local identity_fixture host_uid host_gid expected_uid expected_gid
    identity_fixture="$(docker run --rm --entrypoint /bin/sh "$attr:latest" -c '
        uid_parent="$(awk '\''$1 <= 1 && 1 < $1 + $3 { print $2 + (1 - $1); exit}'\'' /proc/self/uid_map)"
        gid_parent="$(awk '\''$1 <= 1 && 1 < $1 + $3 { print $2 + (1 - $1); exit}'\'' /proc/self/gid_map)"
        test -n "$uid_parent" && test -n "$gid_parent"
        printf "%s:%s:1:1\\n" "$uid_parent" "$gid_parent"
    ')"
    IFS=: read -r host_uid host_gid expected_uid expected_gid <<< "$identity_fixture"
    handoff="$(docker run --rm --env HOST_UID="$host_uid:$host_gid" --env EXPECTED_UID="$expected_uid" --env EXPECTED_GID="$expected_gid" --entrypoint /usr/bin/container-init "$attr:latest" run -- /bin/sh -c 'test "$HOME" = /home/dev && test "$USER" = dev && test "$LOGNAME" = dev && test "$(id -u)" = "$EXPECTED_UID" && test "$(id -g)" = "$EXPECTED_GID" && test "$(stat -c %u:%g /home/dev)" = "$EXPECTED_UID:$EXPECTED_GID"')"
    [[ -z "$handoff" ]]

    local exec_container="nixos-dockers-${image}-${attr//[^a-zA-Z0-9_.-]/-}-exec-$$"
    local exec_output low_level root_output
    echo "==> validating root docker exec Bash bootstrap ($exec_container)"
    containers+=("$exec_container")
    docker run --detach --name "$exec_container" \
        --env HOST_UID="$host_uid:$host_gid" \
        "$attr:latest" /bin/sleep 300 >/dev/null
    wait_for_running "$exec_container"
    wait_for_container_init_backend "$exec_container"
    local readiness_output
    readiness_output="$(docker exec "$exec_container" /usr/bin/dev-env backend wait-ready --startup-timeout 60000)"
    assert_contains "$readiness_output" '"control_plane":"serving"'
    wait_for_initial_runtime "$exec_container" >/dev/null

    exec_output="$(docker exec --env EXPECTED_UID="$expected_uid" --env EXPECTED_GID="$expected_gid" "$exec_container" bash -lc \
        'test "$USER" = dev && test "$HOME" = /home/dev && test "$(id -u)" = "$EXPECTED_UID" && test "$(id -g)" = "$EXPECTED_GID" && test "$(stat -c %u:%g /home/dev)" = "$EXPECTED_UID:$EXPECTED_GID"')"
    [[ -z "$exec_output" ]]

    exec_output="$(docker exec --env EXPECTED_UID="$expected_uid" --env EXPECTED_GID="$expected_gid" "$exec_container" /bin/bash -lc \
        'test "$USER" = dev && test "$HOME" = /home/dev && test "$(id -u)" = "$EXPECTED_UID" && test "$(id -g)" = "$EXPECTED_GID" && test "$(stat -c %u:%g /home/dev)" = "$EXPECTED_UID:$EXPECTED_GID"')"
    [[ -z "$exec_output" ]]

    root_output="$(docker exec -e RUN_AS_ROOT=1 "$exec_container" bash -lc \
        'test "$USER" = root && test "$HOME" = /root && test "$(id -u)" = 0 && test "$(id -g)" = 0 && test "$(stat -c %u:%g /root)" = "0:0" && test "$(stat -c %U /root)" = root')"
    [[ -z "$root_output" ]]

    echo "==> validating abstract backend transport from restricted working directories"
    docker exec --user 0 "$exec_container" /bin/mkdir -p /tmp/dev-env-private
    docker exec --user 0 "$exec_container" /bin/chown "$expected_uid:$expected_gid" /tmp/dev-env-private
    docker exec --user 0 "$exec_container" /bin/chmod 0700 /tmp/dev-env-private
    local transport_output
    transport_output="$(docker exec --user "$expected_uid:$expected_gid" --workdir /tmp \
        "$exec_container" /usr/bin/dev-env doctor --json)"
    assert_contains "$transport_output" '"endpoint": "@dev-env.backend.v5"'
    assert_contains "$transport_output" '"protocol": 5'
    assert_contains "$transport_output" '"peer_authorized": true'
    transport_output="$(docker exec --user "$expected_uid:$expected_gid" --workdir /tmp/dev-env-private \
        "$exec_container" /usr/bin/dev-env doctor --json)"
    assert_contains "$transport_output" '"peer_authorized": true'
    if transport_output="$(docker exec --user "$expected_uid:$expected_gid" "$exec_container" \
        /usr/bin/dev-env backend reload 2>&1)"; then
        echo "non-root peer unexpectedly reloaded the backend" >&2
        return 1
    fi
    assert_contains "$transport_output" 'unauthorized'

    echo "==> validating concurrent docker exec requests"
    local -a concurrent_exec_pids=()
    local index
    for index in 1 2 3; do
        docker exec --user "$expected_uid:$expected_gid" "$exec_container" \
            /usr/bin/dev-env exec -- /bin/sh -c "printf concurrent-$index" \
            > "$tmp_dir/concurrent-exec-$index.out" &
        concurrent_exec_pids+=("$!")
    done
    for index in "${!concurrent_exec_pids[@]}"; do
        wait "${concurrent_exec_pids[$index]}"
        [[ "$(cat "$tmp_dir/concurrent-exec-$((index + 1)).out")" == "concurrent-$((index + 1))" ]]
    done

    exec_output="$(printf '%s\n' 'printf "%s" "nixos-docker stdin handoff"' | docker exec -i "$exec_container" bash)"
    [[ "$exec_output" == 'nixos-docker stdin handoff' ]]

    interactive_output="$(printf '%s\n' 'printf "%s\n" "nixos-docker interactive shell"' 'exit' | script --quiet --return --command "docker exec -it \"$exec_container\" bash" /dev/null)"
    assert_contains "$interactive_output" 'nixos-docker interactive shell'

    low_level="$(docker exec "$exec_container" /bin/sh -c 'test "$(id -u)" = 0 && printf "%s" "${BASH-unset}"')"
    [[ "$low_level" == /bin/sh ]]

    docker rm -f "$exec_container" >/dev/null
    unset 'containers[-1]'

}

test_loaded_image "$image"

echo "Docker image tests passed: $image"
