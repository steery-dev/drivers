#!/usr/bin/env bash
# End-to-end test for release.sh covering package-release weave call awaiting,
# refusal/queued handling before any build starts, build-failure trap reporting,
# happy-path publish, and post-publish shipped failure recovery output.
set -euo pipefail

repo_root=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

setup_fixture() {
  local dir=$1
  mkdir -p "$dir/origin.git" "$dir/work" "$dir/bin" "$dir/toolchain/bin"
  git init --bare --quiet "$dir/origin.git"
  git init --quiet "$dir/work"
  git -C "$dir/work" config user.email "test@example.com"
  git -C "$dir/work" config user.name "Test"
  cp "$repo_root/release.sh" "$dir/work/release.sh"
  chmod +x "$dir/work/release.sh"
  for crate in pi-family claude-code codex acp-family canvas; do
    mkdir -p "$dir/work/$crate"
    touch "$dir/work/$crate/.keep"
  done
  git -C "$dir/work" add .
  git -C "$dir/work" commit --quiet -m "init"
  git -C "$dir/work" remote add origin "$dir/origin.git"
  git -C "$dir/work" push --quiet -u origin HEAD:main

  # Stub rustup: resolves toolchain cargo and tracks installed/added targets.
  cat >"$dir/bin/rustup" <<EOF
#!/usr/bin/env bash
set -euo pipefail
echo "rustup \$*" >>"\$TEST_LOG"
case "\${1:-}" in
  which)
    if [[ "\${2:-}" == "cargo" ]]; then
      echo "$dir/toolchain/bin/cargo"
      exit 0
    fi
    ;;
  target)
    case "\${2:-}" in
      list)
        printf '%s\n' "\${RUSTUP_INSTALLED_TARGETS:-aarch64-apple-darwin
x86_64-apple-darwin
x86_64-unknown-linux-gnu
aarch64-unknown-linux-gnu}"
        exit 0
        ;;
      add)
        exit 0
        ;;
    esac
    ;;
esac
echo "unexpected rustup invocation: \$*" >&2
exit 1
EOF
  chmod +x "$dir/bin/rustup"

  # Stub rustup toolchain cargo: records invocation and materializes expected release binaries.
  cat >"$dir/toolchain/bin/cargo" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
echo "cargo $*" >>"$TEST_LOG"
if [[ "${CARGO_FAIL:-0}" == "1" ]]; then
  echo "simulated cargo failure" >&2
  exit 1
fi
target=""
profile="release"
pkg=""
prev=""
for a in "$@"; do
  if [[ "$prev" == "--target" ]]; then
    target=${a%.2.30}
  elif [[ "$prev" == "--profile" ]]; then
    profile=$a
  elif [[ "$prev" == "-p" ]]; then
    pkg=$a
  fi
  prev=$a
done
crate=${pkg#steery-driver-}
[[ -n "$crate" ]] || crate=$(basename "$PWD")
out_dir="${CARGO_TARGET_DIR:-target}/$target/$profile"
mkdir -p "$out_dir"
case "$crate" in
  pi-family) touch "$out_dir/steery-driver-omp" "$out_dir/steery-driver-pi" ;;
  claude-code) touch "$out_dir/steery-driver-claude-code" ;;
  codex) touch "$out_dir/steery-driver-codex" ;;
  acp-family) touch "$out_dir/steery-driver-gemini" "$out_dir/steery-driver-antigravity" ;;
  canvas) touch "$out_dir/steery-driver-canvas" ;;
esac
EOF
  chmod +x "$dir/toolchain/bin/cargo"

  # Stub release signer for --publish runs.
  cat >"$dir/bin/release-sign.py" <<'EOF'
import os, sys
with open(os.environ["TEST_LOG"], "a") as f:
    f.write("sign " + " ".join(sys.argv[1:]) + "\n")
if os.environ.get("SIGN_FAIL") == "1":
    sys.stderr.write("release-sign.py: this Mac has no release key\n")
    sys.exit(1)
EOF

  # Stub gh: records release create and succeeds.
  cat >"$dir/bin/gh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
echo "gh $*" >>"$TEST_LOG"
EOF
  chmod +x "$dir/bin/gh"

  # Stub steery: handles `weaves call` and `programs pack`.
  cat >"$dir/bin/steery" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
echo "steery $*" >>"$TEST_LOG"
if [[ "$*" == *"programs pack"* ]]; then
  out=""
  prev=""
  for a in "$@"; do
    if [[ "$prev" == "--out" ]]; then
      out=$a
      break
    fi
    prev=$a
  done
  mkdir -p "$out"
  touch "$out/manifest.json"
  exit 0
fi

action=""
has_wait=0
prev=""
for a in "$@"; do
  if [[ "$prev" == "--action" ]]; then
    action=$a
  fi
  case "$a" in
    --wait|--wait=*) has_wait=1 ;;
  esac
  prev=$a
done

# Mirror real `steery weaves call`: omitting --wait immediately returns exit 0 with state=queued.
if [[ $has_wait -eq 0 ]]; then
  printf '{"state":"queued","place":1}\n'
  exit 0
fi

case "$action" in
  build)   printf '%s\n' "${BUILD_RESPONSE:-{\"state\":\"done\"}}" ;;
  shipped) printf '%s\n' "${SHIPPED_RESPONSE:-{\"state\":\"done\"}}" ;;
  fail)    printf '%s\n' "${FAIL_RESPONSE:-{\"state\":\"done\"}}" ;;
  *)       printf '{"state":"done"}\n' ;;
esac
EOF
  chmod +x "$dir/bin/steery"
}

assert_contains() {
  local haystack=$1 needle=$2 label=$3
  if [[ "$haystack" != *"$needle"* ]]; then
    echo "FAIL ($label): expected output to contain: $needle" >&2
    echo "Actual:" >&2
    echo "$haystack" >&2
    exit 1
  fi
}

assert_not_contains() {
  local haystack=$1 needle=$2 label=$3
  if [[ "$haystack" == *"$needle"* ]]; then
    echo "FAIL ($label): expected output NOT to contain: $needle" >&2
    echo "Actual:" >&2
    echo "$haystack" >&2
    exit 1
  fi
}

# 1. Refused build: must await, fail immediately with refusal reason, build nothing, and not call fail/gh.
case1="$tmp/case1"
setup_fixture "$case1"
set +e
err1=$(PATH="$case1/bin:$PATH" STEERY="$case1/bin/steery" STEERY_RELEASE_SIGN="$case1/bin/release-sign.py" TEST_LOG="$case1/log" \
  BUILD_RESPONSE='{"state":"refused","why":"v3.98.28 is published already or older than v3.98.28. Take the next version after v3.98.28, then build again"}' \
  /bin/bash "$case1/work/release.sh" v3.98.28 --publish 2>&1)
code1=$?
set -e
log1=$(cat "$case1/log" 2>/dev/null || true)
[[ $code1 -ne 0 ]] || { echo "FAIL (case1): expected non-zero exit when build is refused, got 0" >&2; exit 1; }
assert_contains "$log1" "--wait" "case1 weaves call uses --wait"
assert_contains "$err1" "v3.98.28 is published already or older than v3.98.28" "case1 prints refusal reason"
assert_not_contains "$log1" "cargo " "case1 skips cargo builds"
assert_not_contains "$log1" "gh " "case1 skips gh release create"
assert_not_contains "$log1" "--action fail" "case1 does not call fail when build was refused"

# 2. Queued (timed-out wait) build: must abort before building.
case2="$tmp/case2"
setup_fixture "$case2"
set +e
err2=$(PATH="$case2/bin:$PATH" STEERY="$case2/bin/steery" STEERY_RELEASE_SIGN="$case2/bin/release-sign.py" TEST_LOG="$case2/log" \
  BUILD_RESPONSE='{"state":"queued","place":2}' \
  /bin/bash "$case2/work/release.sh" v3.98.29 --publish 2>&1)
code2=$?
set -e
log2=$(cat "$case2/log" 2>/dev/null || true)
[[ $code2 -ne 0 ]] || { echo "FAIL (case2): expected non-zero exit when build stays queued, got 0" >&2; exit 1; }
assert_contains "$err2" "queued" "case2 prints queued state"
assert_not_contains "$log2" "cargo " "case2 skips cargo builds"

# 3. Happy path: awaits build, builds all targets with fast ship profile, packs, signs, creates GitHub release, awaits shipped.
case3="$tmp/case3"
setup_fixture "$case3"
PATH="$case3/bin:$PATH" STEERY="$case3/bin/steery" STEERY_RELEASE_SIGN="$case3/bin/release-sign.py" STEERY_CARGO_CACHE_DIR="$case3/warm-cache" TEST_LOG="$case3/log" \
  /bin/bash "$case3/work/release.sh" v3.98.29 --publish
log3=$(cat "$case3/log")
assert_contains "$log3" "--action build" "case3 records build"
assert_contains "$log3" "--profile ship" "case3 builds with fast incremental ship profile"
assert_contains "$log3" "sign sign-release" "case3 signs release manifest"
assert_contains "$log3" "gh release create v3.98.29" "case3 publishes GitHub release"
assert_contains "$log3" "--action shipped" "case3 records shipped"
assert_not_contains "$log3" "--action fail" "case3 does not call fail"

# 4. Shipped failure after GitHub publish: exits non-zero, prints recovery command, does not call fail.
case4="$tmp/case4"
setup_fixture "$case4"
set +e
err4=$(PATH="$case4/bin:$PATH" STEERY="$case4/bin/steery" STEERY_RELEASE_SIGN="$case4/bin/release-sign.py" TEST_LOG="$case4/log" \
  SHIPPED_RESPONSE='{"state":"failed","why":"shipped flow failed"}' \
  /bin/bash "$case4/work/release.sh" v3.98.29 --publish 2>&1)
code4=$?
set -e
log4=$(cat "$case4/log")
[[ $code4 -ne 0 ]] || { echo "FAIL (case4): expected non-zero exit when shipped fails, got 0" >&2; exit 1; }
assert_contains "$err4" "shipped flow failed" "case4 prints shipped failure reason"
assert_contains "$err4" "Record it with:" "case4 prints manual shipped recovery command"
assert_not_contains "$log4" "--action fail" "case4 does not call fail after GitHub publish"

# 5. Build failure mid-build: trap records fail with --wait.
case5="$tmp/case5"
setup_fixture "$case5"
set +e
PATH="$case5/bin:$PATH" STEERY="$case5/bin/steery" STEERY_RELEASE_SIGN="$case5/bin/release-sign.py" TEST_LOG="$case5/log" \
  CARGO_FAIL=1 \
  /bin/bash "$case5/work/release.sh" v3.98.29 --publish >/dev/null 2>&1
code5=$?
set -e
log5=$(cat "$case5/log")
[[ $code5 -ne 0 ]] || { echo "FAIL (case5): expected non-zero exit when cargo fails, got 0" >&2; exit 1; }
assert_contains "$log5" "--action fail" "case5 records fail on build error"
assert_not_contains "$log5" "gh release create" "case5 does not publish after build error"

# 6. Homebrew cargo shadowing PATH: rustup toolchain bin goes first so Homebrew cargo is never called, and missing targets are added before building.
case6="$tmp/case6"
setup_fixture "$case6"
mkdir -p "$case6/homebrew/bin"
cat >"$case6/homebrew/bin/cargo" <<'EOF'
#!/usr/bin/env bash
echo "homebrew-cargo $*" >>"$TEST_LOG"
echo "error[E0463]: can't find crate for core (x86_64-apple-darwin)" >&2
exit 101
EOF
chmod +x "$case6/homebrew/bin/cargo"
PATH="$case6/homebrew/bin:$case6/bin:$PATH" CARGO="$case6/homebrew/bin/cargo" RUSTC="$case6/homebrew/bin/rustc" \
  STEERY="$case6/bin/steery" STEERY_CARGO_CACHE_DIR="$case6/warm-cache" TEST_LOG="$case6/log" \
  RUSTUP_INSTALLED_TARGETS="aarch64-apple-darwin" \
  /bin/bash "$case6/work/release.sh" v3.98.29 --no-pack
log6=$(cat "$case6/log")
assert_contains "$log6" "rustup which cargo" "case6 resolves toolchain via rustup which cargo"
assert_contains "$log6" "rustup target add x86_64-apple-darwin x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu" "case6 installs missing targets"
assert_contains "$log6" "cargo build --profile ship --locked --target x86_64-apple-darwin" "case6 builds Intel Mac target with rustup cargo"
assert_not_contains "$log6" "homebrew-cargo" "case6 never invokes shadowing Homebrew cargo"

# 7. Missing rustup: exits 1 with one clear line before recording build or running cargo.
case7="$tmp/case7"
setup_fixture "$case7"
set +e
err7=$(PATH="$case7/bin:$PATH" RUSTUP="" STEERY="$case7/bin/steery" STEERY_RELEASE_SIGN="$case7/bin/release-sign.py" TEST_LOG="$case7/log" \
  /bin/bash "$case7/work/release.sh" v3.98.29 --publish 2>&1)
code7=$?
set -e
log7=$(cat "$case7/log" 2>/dev/null || true)
[[ $code7 -ne 0 ]] || { echo "FAIL (case7): expected non-zero exit when rustup is missing, got 0" >&2; exit 1; }
assert_contains "$err7" "release.sh: rustup is missing" "case7 prints clear missing-rustup message"
assert_not_contains "$log7" "--action build" "case7 stops before recording build"
assert_not_contains "$log7" "cargo " "case7 stops before building"

# 8. Shallow clone: refuses --publish before signing preflight, recording build, or compiling.
case8="$tmp/case8"
setup_fixture "$case8"
git -C "$case8/work" commit --quiet --allow-empty -m "second"
git -C "$case8/work" push --quiet origin HEAD:main
git clone --quiet --depth=1 -b main "file://$case8/origin.git" "$case8/shallow"
set +e
err8=$(PATH="$case8/bin:$PATH" STEERY="$case8/bin/steery" STEERY_RELEASE_SIGN="$case8/bin/release-sign.py" TEST_LOG="$case8/log" \
  /bin/bash "$case8/shallow/release.sh" v3.98.29 --publish 2>&1)
code8=$?
set -e
log8=$(cat "$case8/log" 2>/dev/null || true)
[[ $code8 -ne 0 ]] || { echo "FAIL (case8): expected non-zero exit on shallow clone, got 0" >&2; exit 1; }
assert_contains "$err8" "shallow clone" "case8 prints shallow-clone refusal"
assert_not_contains "$log8" "sign sign-release" "case8 stops before signing preflight"
assert_not_contains "$log8" "--action build" "case8 stops before recording build"
assert_not_contains "$log8" "cargo " "case8 stops before building"

# 9. Signing-key preflight failure: exits 1 before recording build or compiling.
case9="$tmp/case9"
setup_fixture "$case9"
set +e
err9=$(PATH="$case9/bin:$PATH" STEERY="$case9/bin/steery" STEERY_RELEASE_SIGN="$case9/bin/release-sign.py" TEST_LOG="$case9/log" \
  SIGN_FAIL=1 \
  /bin/bash "$case9/work/release.sh" v3.98.29 --publish 2>&1)
code9=$?
set -e
log9=$(cat "$case9/log" 2>/dev/null || true)
[[ $code9 -ne 0 ]] || { echo "FAIL (case9): expected non-zero exit when signing preflight fails, got 0" >&2; exit 1; }
assert_contains "$err9" "no release key" "case9 prints signer preflight error"
assert_contains "$log9" "sign sign-release" "case9 invokes signing preflight"
assert_not_contains "$log9" "--action build" "case9 stops before recording build"
assert_not_contains "$log9" "cargo " "case9 stops before building"

echo "PASS: all 9 release.sh end-to-end scenarios passed"
