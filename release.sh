#!/usr/bin/env bash
# Builds every driver for every target Steery runs on, packs them into a release
# (PROTOCOL.md §7.1 in steery-dev/sdk) and, with --publish, publishes it on GitHub and
# records it on Steery's drivers-releases train.
#
#   ./release.sh <tag> [--publish] [--no-pack]
#
# Needs cargo-zigbuild and zig, the four targets installed with rustup, and `steery`
# on PATH (or STEERY=/path/to/steery) for the pack step; --publish also needs `steery`
# signed in to the steery-dev workspace, and STEERY_RELEASE_SIGN: the path of Steery's
# release signer (release-sign.py), run on a Mac that holds a release key. Steery adds
# these drivers only from a signed release. A `runtime-minimum` file at the root names the
# oldest Steery runtime that reads what these drivers send; the manifest carries it, so an
# older runtime keeps the drivers it runs.
set -euo pipefail

usage() { echo "usage: $0 <tag> [--publish] [--no-pack]" >&2; exit 2; }
[[ $# -ge 1 ]] || usage
tag=$1; shift
publish=0 pack=1
for arg in "$@"; do
  case $arg in
    --publish) publish=1 ;;
    --no-pack) pack=0 ;;
    *) usage ;;
  esac
done
# A published release carries a signature, so a publish run needs the signer before it builds.
if [[ $publish -eq 1 ]]; then
  [[ -f ${STEERY_RELEASE_SIGN:-} ]] || { echo "release.sh: --publish needs STEERY_RELEASE_SIGN, the path of Steery's release signer" >&2; exit 1; }
  signer=$(cd "$(dirname "$STEERY_RELEASE_SIGN")" && pwd)/$(basename "$STEERY_RELEASE_SIGN")
fi

root=$(cd "$(dirname "$0")" && pwd)
cd "$root"

# Linux builds link glibc 2.30 at most, so they run in every current Linux image.
targets=(aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-gnu.2.30 aarch64-unknown-linux-gnu.2.30)

# Resolve the rust-toolchain.toml compiler through rustup and put its toolchain bin first
# on PATH so a Homebrew rustc/cargo earlier in PATH never shadows rustup's targets.
rustup_bin=""
if [[ ${RUSTUP+x} ]]; then
  if [[ -n "$RUSTUP" ]]; then
    rustup_bin=$(command -v "$RUSTUP" 2>/dev/null || true)
  fi
elif ! rustup_bin=$(command -v rustup 2>/dev/null); then
  for candidate in "${CARGO_HOME:-$HOME/.cargo}/bin/rustup" /opt/homebrew/opt/rustup/bin/rustup /usr/local/opt/rustup/bin/rustup; do
    if [[ -x "$candidate" ]]; then
      rustup_bin=$candidate
      break
    fi
  done
fi
if [[ -z "$rustup_bin" ]]; then
  echo "release.sh: rustup is missing; install rustup (https://rustup.rs) so release.sh can use rust-toolchain.toml" >&2
  exit 1
fi
unset RUSTUP_TOOLCHAIN CARGO RUSTC
if ! cargo_bin=$("$rustup_bin" which cargo) || [[ -z "$cargo_bin" ]]; then
  echo "release.sh: rustup could not resolve cargo for rust-toolchain.toml" >&2
  exit 1
fi
toolchain_bin=$(cd "$(dirname "$cargo_bin")" && pwd)
cargo_home_bin="${CARGO_HOME:-$HOME/.cargo}/bin"
case ":$PATH:" in
  *":$cargo_home_bin:"*) ;;
  *)
    if [[ -d "$cargo_home_bin" ]]; then
      PATH="$PATH:$cargo_home_bin"
    fi
    ;;
esac
export PATH="$toolchain_bin:$PATH"

installed_targets=$("$rustup_bin" target list --installed)
missing_targets=()
for zig_target in "${targets[@]}"; do
  target=${zig_target%.2.30}
  case $'\n'"$installed_targets"$'\n' in
    *$'\n'"$target"$'\n'*) ;;
    *) missing_targets+=("$target") ;;
  esac
done
if [[ ${#missing_targets[@]} -gt 0 ]]; then
  "$rustup_bin" target add "${missing_targets[@]}"
fi

# A published release is recorded on Steery's drivers-releases train (weave
# `package-release`): `build` as this script starts, then `shipped`, or `fail` if it stops
# first. Each takes the release as `version`, and the commit's URL as `commit` (`fail`: the
# `reason`). The train's release-of-commit then finds the first release that carries a commit.
# Wait for each action's flow and require `state == "done"` because `weaves call` exits 0
# with JSON `{"state": "queued"|"refused"|"failed", ...}` when unawaited or refused.
record() {
  local action=$1 args=$2 said
  shift 2
  said=$("${STEERY:-steery}" --workspace steery-dev weaves call --wait=120 \
    --address resource/drivers-releases --action "$action" --arguments "$args" \
    ${@+"$@"} </dev/null) || return 1
  python3 -c '
import json, sys
action, raw = sys.argv[1], sys.argv[2]
try:
    answer = json.loads(raw)
except Exception as exc:
    sys.stderr.write("release.sh: drivers-releases %s returned invalid JSON (%s): %s\n" % (action, exc, raw))
    sys.exit(1)
if not isinstance(answer, dict):
    sys.stderr.write("release.sh: drivers-releases %s returned unexpected payload: %s\n" % (action, raw))
    sys.exit(1)
state = answer.get("state")
if state == "done":
    sys.exit(0)
why = answer.get("why") or ""
if not why and answer.get("cards"):
    why = ", ".join(str(c) for c in answer["cards"])
if not why and answer.get("place") is not None:
    why = "place %s in queue" % answer["place"]
detail = (": " + why) if why else ""
sys.stderr.write("release.sh: drivers-releases %s %s%s\n" % (action, state or "unknown", detail))
sys.exit(1)
' "$action" "$said"
}
# A UUIDv7, the id `weaves call` takes: the same id again reads the act and acts nothing.
uuid7() {
  local ms hex
  ms=$(printf '%012x' $(($(date +%s) * 1000)))
  hex=$(od -An -N10 -tx1 /dev/urandom | tr -d ' \n')
  printf '%s-%s-7%s-%x%s-%s\n' "${ms:0:8}" "${ms:8:4}" "${hex:0:3}" $((8 + (0x${hex:3:1} & 3))) "${hex:4:3}" "${hex:7:12}"
}
step=building
publish_target_root=""
seq=""
preflight_sign() {
  local preflight_dir rc=0
  preflight_dir=$(mktemp -d "${TMPDIR:-/tmp}/steery-release-sign-preflight.XXXXXX")
  python3 -c '
import json, sys
with open(sys.argv[3], "w", encoding="utf-8") as fh:
    json.dump({
        "release": sys.argv[1],
        "programs": [{
            "id": "preflight",
            "kind": sys.argv[2],
            "files": {"aarch64-apple-darwin": {"archive": "preflight.tar.gz", "sha256": "0" * 64}},
        }],
    }, fh)
' "$tag" driver "$preflight_dir/preflight.json"
  python3 "$signer" sign-release --kind programs --channel https://github.com/steery-dev/drivers \
    --manifest "$preflight_dir/preflight.json" --commit "$commit" --seq "$seq" \
    --out "$preflight_dir/preflight.sig" >/dev/null || rc=$?
  rm -rf "$preflight_dir"
  return "$rc"
}
if [[ $publish -eq 1 ]]; then
  [[ $pack -eq 1 ]] || { echo "release.sh: --publish needs the pack step" >&2; exit 2; }
  [[ -z $(git status --porcelain) ]] || { echo "release.sh: working tree is dirty; commit or stash changes before --publish" >&2; exit 1; }
  if [[ $(git rev-parse --is-shallow-repository) == true ]]; then
    echo "release.sh: cannot --publish from a shallow clone (git rev-list --count would collapse --seq); run git fetch --unshallow first" >&2
    exit 1
  fi
  # Releases run side by side: tag the commit this build came from, never the default
  # branch's tip, which another release may have moved.
  commit=$(git rev-parse HEAD)
  git fetch --quiet origin
  git merge-base --is-ancestor "$commit" origin/main || { echo "release.sh: $commit is not an ancestor of origin/main; merge it first" >&2; exit 1; }
  seq=$(git rev-list --count "$commit")
  # Verify the release key, authority chain, and signer command before recording build or compiling.
  preflight_sign
  publish_target_root=$(mktemp -d "${TMPDIR:-/tmp}/steery-drivers-release.XXXXXX")
  build_recorded=0
  published=0
  trap 'code=$?; [[ -n "$publish_target_root" ]] && rm -rf "$publish_target_root"; if [[ $code -ne 0 && $build_recorded -eq 1 && $published -eq 0 ]]; then
    record fail "{\"version\":\"$tag\",\"reason\":\"release.sh exited $code while $step\"}" || true
  fi' EXIT
  export RUSTC_WRAPPER=""
  export CARGO_BUILD_RUSTC_WRAPPER=""
  export CARGO_INCREMENTAL=0
  unset CARGO_TARGET_DIR
  commit_url=https://github.com/steery-dev/drivers/commit/$commit
  record build "{\"version\":\"$tag\",\"commit\":\"$commit_url\"}"
  build_recorded=1
fi

# Each driver says this release in `initialize` (`program.release`, .cargo/config.toml).
export STEERY_PROGRAM_RELEASE=$tag
profile=${STEERY_RELEASE_PROFILE:-ship}
if [[ $publish -eq 1 ]]; then
  cache_root=$publish_target_root
else
  # Keep incremental builds active even under CI=true (agent shells) and share a warm target
  # directory per crate across worktrees so cross-target builds reuse compiled dependencies.
  export CARGO_INCREMENTAL=1
  if [[ -z "${STEERY_CARGO_CACHE_DIR:-}" ]]; then
    if [[ $(uname -s) == Darwin ]]; then
      cache_root="$HOME/Library/Caches/steery/cargo/drivers"
    else
      cache_root="${XDG_CACHE_HOME:-$HOME/.cache}/steery/cargo/drivers"
    fi
  else
    cache_root=$STEERY_CARGO_CACHE_DIR
  fi
fi

# Each workspace crate and the executables it builds.
crates=(pi-family:steery-driver-omp,steery-driver-pi claude-code:steery-driver-claude-code codex:steery-driver-codex acp-family:steery-driver-gemini,steery-driver-antigravity canvas:steery-driver-canvas)
workspace_target=${CARGO_TARGET_DIR:-"$cache_root"}

rm -rf dist
for zig_target in "${targets[@]}"; do
  target=${zig_target%.2.30}
  # zig 0.16 refuses the `-oso_prefix` rustc passes for Apple targets; a Mac links its own
  # targets with Apple's linker.
  build=(cargo zigbuild)
  [[ $target == *-apple-darwin && $(uname -s) == Darwin ]] && build=(cargo build)
  mkdir -p "dist/$target"
  for entry in "${crates[@]}"; do
    crate=${entry%%:*}
    step="building $crate for $target"
    CARGO_TARGET_DIR="$workspace_target" "${build[@]}" --profile "$profile" --locked --target "$zig_target" -p "steery-driver-$crate"
    IFS=, read -ra bins <<<"${entry#*:}"
    for bin in "${bins[@]}"; do
      cp "$workspace_target/$target/$profile/$bin" "dist/$target/"
    done
  done
done

[[ $pack -eq 1 ]] || exit 0
folders=()
for zig_target in "${targets[@]}"; do
  target=${zig_target%.2.30}
  folders+=("$target=dist/$target")
done
step=packing
minimum=()
[[ -f runtime-minimum ]] && minimum=(--runtime-minimum "$(tr -d '[:space:]' < runtime-minimum)")
"${STEERY:-steery}" programs pack --release "$tag" ${minimum[@]+"${minimum[@]}"} \
  --out dist/release "${folders[@]}"

[[ $publish -eq 1 ]] || exit 0
step=signing
# The signature is a file beside the manifest, which the release uploads with it.
python3 "$signer" sign-release --kind programs --channel https://github.com/steery-dev/drivers \
  --manifest dist/release/steery-programs.json --commit "$commit" --seq "$seq"
step="publishing on GitHub"
# Pass --generate-notes and disable prompts so TTY runs never block waiting for title or notes input.
GH_PROMPT_DISABLED=1 gh release create "$tag" --title "$tag" --target "$commit" --generate-notes dist/release/* </dev/null
published=1
shipment="{\"version\":\"$tag\",\"commit\":\"$commit_url\"}"
id=$(uuid7)
record shipped "$shipment" --id "$id" \
  --words "Published [its GitHub release](https://github.com/steery-dev/drivers/releases/tag/$tag)" || {
  echo "release.sh: $tag is published, but drivers-releases did not record it. Record it with:" >&2
  echo "  steery --workspace steery-dev weaves call --wait=120 --address resource/drivers-releases --action shipped --id $id --arguments '$shipment'" >&2
  exit 1
}
