#!/bin/bash
# Read-only verifier for a staged rusti installation, checking both installed
# release files/symlinks and the running rustid executable in /proc.
set -euo pipefail
export LC_ALL=C

usage() {
    cat <<'EOF'
Usage: verify-rusti-install.sh [OPTIONS]

Verify both installed rusti binaries (versioned release layout, SHA256SUMS,
PATH symlinks, rustictl --version) and the running rustid executable
(/proc/<pid>/exe path, deletion state, SHA-256 digest, and optional doctor).

Options:
  --desktop-pair            Verify only rusti-stage's rustid + rustictl pair
                            (defaults: /usr/local/lib/rusti/desktop and /usr/local/bin)
  --root DIR                Install root (default: $HOME/.local/opt/rusti)
  --bin-dir DIR             PATH bin dir (default: $HOME/.local/bin)
  --expected-release NAME   Require current symlink to point to releases/NAME
  --pid PID                 Verify this specific rustid PID
  --offline                 Verify installed files only (skip /proc and doctor)
  --no-doctor               Skip live `rustictl doctor --json` check
  --socket PATH             Pass --socket PATH to `rustictl doctor --json`
  -h, --help                Show this help text
EOF
}

fail() {
    printf 'verify-rusti-install: FAIL: %s\n' "$1" >&2
    exit 1
}

root=""
bin_dir=""
expected_release=""
target_pid=""
offline=0
desktop_pair=0
run_doctor=1
socket_path=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --desktop-pair)
            desktop_pair=1
            shift
            ;;
        --root)
            [[ $# -ge 2 && -n $2 ]] || fail "--root requires a non-empty directory argument"
            root=$2
            shift 2
            ;;
        --bin-dir)
            [[ $# -ge 2 && -n $2 ]] || fail "--bin-dir requires a non-empty directory argument"
            bin_dir=$2
            shift 2
            ;;
        --expected-release)
            [[ $# -ge 2 && -n $2 ]] || fail "--expected-release requires a non-empty release name"
            expected_release=$2
            shift 2
            ;;
        --pid)
            [[ $# -ge 2 && -n $2 ]] || fail "--pid requires a non-empty numeric PID"
            target_pid=$2
            shift 2
            ;;
        --offline)
            offline=1
            shift
            ;;
        --no-doctor)
            run_doctor=0
            shift
            ;;
        --socket)
            [[ $# -ge 2 && -n $2 ]] || fail "--socket requires a non-empty path"
            socket_path=$2
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            fail "unknown argument: $1"
            ;;
    esac
done

if (( desktop_pair )); then
    root=${root:-/usr/local/lib/rusti/desktop}
    bin_dir=${bin_dir:-/usr/local/bin}
fi

if [[ -z $root ]]; then
    if [[ -n ${RUSTI_INSTALL_ROOT:-} ]]; then
        root=$RUSTI_INSTALL_ROOT
    elif [[ -n ${HOME:-} ]]; then
        root="$HOME/.local/opt/rusti"
    else
        fail "HOME is unset and neither --root nor RUSTI_INSTALL_ROOT was provided"
    fi
fi

if [[ -z $bin_dir ]]; then
    if [[ -n ${RUSTI_BIN_DIR:-} ]]; then
        bin_dir=$RUSTI_BIN_DIR
    elif [[ -n ${HOME:-} ]]; then
        bin_dir="$HOME/.local/bin"
    else
        fail "HOME is unset and neither --bin-dir nor RUSTI_BIN_DIR was provided"
    fi
fi

if [[ $offline -eq 1 && -n $target_pid ]]; then
    fail "--offline and --pid cannot be combined"
fi

if [[ -n $expected_release ]]; then
    if [[ ! $expected_release =~ ^[A-Za-z0-9._-]+$ || $expected_release == "." || $expected_release == ".." ]]; then
        fail "invalid --expected-release name: $expected_release"
    fi
fi

if [[ -n $target_pid && ! $target_pid =~ ^[1-9][0-9]*$ ]]; then
    fail "invalid --pid value: $target_pid"
fi

# 1. Verify versioned release root and `current` symlink.
[[ -d $root ]] || fail "install root directory does not exist"
root=$(readlink -f -- "$root") || fail "cannot resolve install root directory"
releases_dir="$root/releases"
[[ -d $releases_dir && ! -L $releases_dir ]] || fail "missing non-symlink releases directory under install root"
current_link="$root/current"
[[ -L $current_link ]] || fail "missing current release symlink under install root"

resolved_releases=$(readlink -f -- "$releases_dir") || fail "cannot resolve releases directory"
resolved_current=$(readlink -f -- "$current_link") || fail "broken current release symlink"
[[ -d $resolved_current ]] || fail "current symlink does not resolve to a directory"
[[ $resolved_current == "$resolved_releases/"* ]] ||
    fail "current symlink resolves outside releases directory"

active_release=${resolved_current#"$resolved_releases/"}
if [[ -z $active_release || $active_release == */* ]]; then
    fail "current symlink must point to a direct child of releases/: got '$active_release'"
fi

[[ $active_release =~ ^[A-Za-z0-9._-]+$ && $(readlink -- "$current_link") == "releases/$active_release" ]] ||
    fail "current must link directly to releases/NAME"

if [[ -n $expected_release && $active_release != "$expected_release" ]]; then
    fail "active release is '$active_release', expected '$expected_release'"
fi

# 2. Verify staged binaries and SHA256SUMS manifest inside the active release.
files=(rustid rustictl)
if (( desktop_pair )); then
    [[ $active_release =~ ^[0-9][a-zA-Z0-9._-]{0,62}$ ]] || fail "invalid desktop release name"
    printf 'Checking desktop pair only. Session helpers are outside this release.\n'
fi
for helper in rusti-session rusti-session-action; do
    if (( desktop_pair )); then
        [[ ! -e $resolved_current/$helper && ! -L $resolved_current/$helper ]] ||
            fail "session helper in a desktop pair release"
        continue
    fi
    if [[ -e $resolved_current/$helper || -L $resolved_current/$helper ||
          -e $bin_dir/$helper || -L $bin_dir/$helper ]]; then
        files+=(rusti-session rusti-session-action)
        break
    fi
done
for bin in "${files[@]}"; do
    staged="$resolved_current/$bin"
    [[ -f $staged && ! -L $staged && -r $staged && -x $staged ]] ||
        fail "missing readable executable regular file in active release '$active_release': $bin"
done

sums_file="$resolved_current/SHA256SUMS"
[[ -f $sums_file && ! -L $sums_file && -r $sums_file ]] ||
    fail "missing readable SHA256SUMS manifest in release '$active_release'"

# Generate the canonical manifest ourselves. Never open paths supplied by a manifest.
(
    cd -- "$resolved_current" || exit 1
    sha256sum "${files[@]}" | cmp -s - SHA256SUMS
) || fail "SHA256SUMS verification failed for release '$active_release'"

# 3. Verify PATH bin-dir symlinks resolve to the active release binaries.
[[ -d $bin_dir ]] || fail "bin directory does not exist"
resolved_bin_dir=$(readlink -f -- "$bin_dir") || fail "cannot resolve bin directory"
for bin in "${files[@]}"; do
    link_path="$resolved_bin_dir/$bin"
    [[ -L $link_path ]] || fail "expected symlink in bin directory: $bin"
    resolved_bin=$(readlink -f -- "$link_path") || fail "broken symlink in bin directory: $bin"
    [[ $resolved_bin == "$resolved_current/$bin" ]] ||
        fail "bin symlink '$bin' does not resolve to active release '$active_release'"
    [[ $(readlink -- "$link_path") == "$current_link/$bin" ]] ||
        fail "bin symlink '$bin' must use the absolute path through current"
done

installed_rustid="$resolved_current/rustid"
installed_sha=$({ sha256sum <"$installed_rustid"; } 2>/dev/null | awk '{print $1}') ||
    fail "failed to compute SHA-256 of installed rustid"
[[ $installed_sha =~ ^[0-9a-fA-F]{64}$ ]] ||
    fail "invalid SHA-256 digest for installed rustid"

cli_version_out=$(timeout -k 1s -- 5s "$resolved_current/rustictl" --version 2>/dev/null) ||
    fail "installed rustictl --version failed"
cli_version=${cli_version_out%%$'\n'*}
[[ -n $cli_version ]] || fail "installed rustictl --version returned empty output"

# 4. Verify running rustid executable in /proc unless --offline.
running_status="skipped (--offline)"
if [[ $offline -eq 0 ]]; then
    if [[ -n $target_pid ]]; then
        pid="$target_pid"
        [[ -d "/proc/$pid" && -O "/proc/$pid" ]] ||
            fail "PID $pid does not exist or is not owned by the current user"
    else
        pids=()
        for proc_dir in /proc/[0-9]*; do
            [[ -d $proc_dir && -O $proc_dir ]] || continue
            p=${proc_dir#/proc/}
            [[ $p != "$$" ]] || continue
            { IFS= read -r comm <"$proc_dir/comm"; } 2>/dev/null || continue
            if [[ $comm == "rustid" ]]; then
                pids+=("$p")
            fi
        done
        if [[ ${#pids[@]} -eq 0 ]]; then
            fail "no running rustid process found for current user (use --offline before login)"
        elif [[ ${#pids[@]} -gt 1 ]]; then
            fail "multiple running rustid processes found (${pids[*]}); never run a second shell"
        fi
        pid="${pids[0]}"
    fi

    raw_exe=$(readlink -- "/proc/$pid/exe" 2>/dev/null) ||
        fail "cannot read /proc/$pid/exe (check permissions or process state)"
    if [[ $raw_exe == *" (deleted)" ]]; then
        fail "running rustid (PID $pid) executes an unlinked/overwritten binary; restart rustid"
    fi

    resolved_exe=$(readlink -f -- "/proc/$pid/exe" 2>/dev/null) ||
        fail "cannot resolve /proc/$pid/exe"
    if [[ $resolved_exe != "$installed_rustid" ]]; then
        fail "running rustid (PID $pid) does not match active release '$active_release' (restart rustid after update/rollback)"
    fi

    running_sha=$({ sha256sum <"/proc/$pid/exe"; } 2>/dev/null | awk '{print $1}') ||
        fail "cannot hash /proc/$pid/exe"
    [[ $running_sha =~ ^[0-9a-fA-F]{64}$ ]] ||
        fail "invalid SHA-256 digest for /proc/$pid/exe"
    if [[ $running_sha != "$installed_sha" ]]; then
        fail "running rustid (PID $pid) digest mismatch against installed release '$active_release'"
    fi
    running_status="ok (pid=$pid)"

    # 5. Live health check via `rustictl doctor --json` unless --no-doctor.
    if [[ $run_doctor -eq 1 ]]; then
        doctor_cmd=("$resolved_current/rustictl")
        if [[ -n $socket_path ]]; then
            doctor_cmd+=("--socket=$socket_path")
        fi
        doctor_cmd+=(doctor --json)
        doctor_out=$(timeout -k 1s -- 8s "${doctor_cmd[@]}" 2>/dev/null) ||
            fail "rustictl doctor --json failed"
        command -v jq >/dev/null || fail "jq required for doctor JSON verification"
        printf '%s\n' "$doctor_out" |
            jq -se 'length == 1 and (.[0] | type == "object" and .ok == true)' >/dev/null 2>&1 ||
            fail "rustictl doctor --json reported unhealthy daemon"
    fi
fi

[[ $(readlink -f -- "$current_link") == "$resolved_current" ]] || fail "release changed during verification"
if [[ $offline -eq 0 ]]; then
    [[ $(readlink -- "/proc/$pid/exe") == "$installed_rustid" ]] || fail "running executable changed during verification"
fi

printf 'verify-rusti-install: OK release=%s version="%s" rustid_sha256=%s running=%s\n' \
    "$active_release" "$cli_version" "${installed_sha:0:16}" "$running_status"
