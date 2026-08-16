#!/bin/sh
set -eu

fail() {
  echo "supply-chain check failed: $1" >&2
  exit 1
}

workflows=.github/workflows

awk '
/^[[:space:]]*(-[[:space:]]+)?uses:[[:space:]]*/ {
  original = $0
  ref = $0
  sub(/^[[:space:]]*(-[[:space:]]+)?uses:[[:space:]]*/, "", ref)
  sub(/[[:space:]]+#.*/, "", ref)
  if (ref ~ /^\.\//) next
  count = split(ref, parts, "@")
  sha = parts[count]
  if (count != 2 || length(sha) != 40 || sha ~ /[^0-9a-f]/ ||
      original !~ /#[[:space:]]*[^[:space:]]/) {
    printf "%s:%d: mutable or undocumented action: %s\n", FILENAME, FNR, ref > "/dev/stderr"
    bad = 1
  }
}
END { exit bad }
' "$workflows"/*.yml || fail "external actions need 40-hex pins and version comments"

awk '
/^[[:space:]]*runs-on:[[:space:]]*/ {
  runner = $0
  sub(/^[[:space:]]*runs-on:[[:space:]]*/, "", runner)
  sub(/[[:space:]]+#.*/, "", runner)
  if (runner != "ubuntu-24.04") {
    printf "%s:%d: mutable runner: %s\n", FILENAME, FNR, runner > "/dev/stderr"
    bad = 1
  }
}
END { exit bad }
' "$workflows"/*.yml || fail "workflow runners must be ubuntu-24.04"

for toolchain in rust-toolchain.toml firmware/rust-toolchain.toml; do
  test "$(grep -c '^channel = ' "$toolchain")" -eq 1 &&
    grep -Fqx 'channel = "1.97.1"' "$toolchain" ||
    fail "$toolchain must select Rust 1.97.1 exactly"
done

for fuzz_source in .github/workflows/fuzz.yml fuzz/README.md; do
  if sed 's/nightly-2026-08-01//g' "$fuzz_source" | grep -n nightly; then
    fail "$fuzz_source contains an unpinned or inconsistent nightly"
  fi
done
grep -Fq 'RUSTUP_TOOLCHAIN: nightly-2026-08-01' .github/workflows/fuzz.yml &&
  grep -Fq 'toolchain: nightly-2026-08-01' .github/workflows/fuzz.yml &&
  grep -Fq 'cargo +nightly-2026-08-01 fuzz run' .github/workflows/fuzz.yml ||
  fail "fuzz action, environment, and invocation must share one nightly"

dockerfiles=$(find . -path './.git' -prune -o -path '*/target' -prune -o \
  -type f \( -name Dockerfile -o -name 'Dockerfile.*' \) -print)
test -n "$dockerfiles" || fail "no Dockerfile found"
for dockerfile in $dockerfiles; do
  awk '
  toupper($1) == "FROM" {
    image = $2
    if (image ~ /^--platform=/) image = $3
    count = split(image, parts, "@sha256:")
    if (count != 2 || parts[1] !~ /:/ || length(parts[2]) != 64 || parts[2] ~ /[^0-9a-f]/) {
      printf "%s:%d: base image lacks an exact tag+digest: %s\n", FILENAME, FNR, image > "/dev/stderr"
      bad = 1
    }
  }
  END { exit bad }
  ' "$dockerfile" || fail "every Docker base must use a lowercase sha256 digest"
done

grep -Fqx 'FROM python:3.13-slim-bookworm@sha256:00faa2debb87529f9f0764e9491d8ba400a3678976616c3bd7cb193745ac20d1 AS release-files' website/Dockerfile &&
  grep -Fqx 'FROM rust:1.97.1-slim-bookworm@sha256:2775a09d208ff0d7c1f50490c45b62db929e87ba1dcbc3f2132ac71a704bcdd3 AS builder' website/Dockerfile &&
  grep -Fqx 'FROM debian:bookworm-slim@sha256:abd67ffcfa541b485a3dff59865ab629aa048a6c613e639d36e7456b0b229241' website/Dockerfile ||
  fail "website Docker bases differ from the reviewed pins"

awk '
/^[[:space:]]*tool:[[:space:]]*/ {
  tools = $0
  sub(/^[[:space:]]*tool:[[:space:]]*/, "", tools)
  count = split(tools, entries, ",")
  for (i = 1; i <= count; i++) {
    gsub(/^[[:space:]]+|[[:space:]]+$/, "", entries[i])
    fields = split(entries[i], pinned, "@")
    if (fields != 2 || pinned[2] !~ /^[0-9]+([.][0-9]+)+$/) {
      printf "%s:%d: unversioned installed tool: %s\n", FILENAME, FNR, entries[i] > "/dev/stderr"
      bad = 1
    }
  }
}
END { exit bad }
' "$workflows"/*.yml || fail "workflow-installed tools need exact numeric versions"

install_files=$(find . -path './.git' -prune -o -path '*/target' -prune -o \
  -path './scripts/test-supply-chain.sh' -prune -o -type f \
  \( -name '*.md' -o -name '*.sh' -o -name Dockerfile -o -name 'Dockerfile.*' \) -print)
for install_file in $install_files; do
  awk '
  /cargo install/ && $0 !~ /--version[[:space:]]+=?[0-9]+([.][0-9]+)+/ {
    printf "%s:%d: cargo install lacks an exact version\n", FILENAME, FNR > "/dev/stderr"
    bad = 1
  }
  END { exit bad }
  ' "$install_file" || fail "cargo install commands must be versioned"
done

publisher="$workflows/build-bin.yml"
deployment="$workflows/docker.yml"
if grep -Eq 'rust-cache|actions/cache|cache-(from|to):|restore-keys:|install-action|cargo-binstall|binstall|(^|[^[:alnum:]_-])just([^[:alnum:]_-]|$)' "$publisher"; then
  fail "firmware publisher must not use caches or external tool installers"
fi
for permission in 'contents: write' 'id-token: write' 'attestations: write'; do
  test "$(grep -Fxc "  $permission" "$publisher")" -eq 1 ||
    fail "firmware publisher lacks exact $permission permission"
done
grep -Fq '          test ! -e target' "$publisher" &&
  grep -Fq '          test ! -e firmware/target' "$publisher" ||
  fail "firmware publisher must prove both output directories are absent"
test "$(grep -Fxc '          set -euo pipefail' "$publisher")" -eq 1 &&
  test "$(grep -Fxc '          cargo install espflash --version =4.5.0 --locked' "$publisher")" -eq 1 &&
  test "$(grep -Fxc '          (cd firmware && cargo build --locked --release)' "$publisher")" -eq 1 &&
  test "$(grep -Fxc '          mkdir -p target' "$publisher")" -eq 1 &&
  test "$(grep -Fxc '          espflash save-image --chip esp32c3 --flash-size 16mb --partition-table firmware/partitions.csv --target-app-partition app0 firmware/target/riscv32imc-unknown-none-elf/release/ferris-firmware target/ferris-reader-x3.bin' "$publisher")" -eq 1 ||
  fail "firmware publisher must use the exact reviewed install/build/save commands"
grep -Fqx '    cd firmware && cargo build --locked --release' justfile ||
  fail "just bin must build firmware with the lockfile"
test "$(grep -Fc 'actions/attest-build-provenance@43d14bc2b83dec42d39ecae14e916627a18bb661 # v3' "$publisher")" -eq 1 &&
  test "$(grep -Fc 'subject-path: target/ferris-reader-x3.bin' "$publisher")" -eq 1 ||
  fail "firmware publisher lacks the reviewed provenance action or subject"
install_line=$(grep -nF '          cargo install espflash --version =4.5.0 --locked' "$publisher" | cut -d: -f1)
build_line=$(grep -nF '          (cd firmware && cargo build --locked --release)' "$publisher" | cut -d: -f1)
save_line=$(grep -nF '          espflash save-image ' "$publisher" | cut -d: -f1)
attest_line=$(grep -nF 'actions/attest-build-provenance@43d14bc2b83dec42d39ecae14e916627a18bb661' "$publisher" | cut -d: -f1)
subject_line=$(grep -nF 'subject-path: target/ferris-reader-x3.bin' "$publisher" | cut -d: -f1)
release_line=$(grep -nF '          gh release create ' "$publisher" | cut -d: -f1)
test "$install_line" -lt "$build_line" && test "$build_line" -lt "$save_line" &&
  test "$save_line" -lt "$attest_line" && test "$attest_line" -lt "$subject_line" &&
  test "$subject_line" -lt "$release_line" ||
  fail "firmware must be built, attested, then released in that order"

test "$(grep -Fxc '      attestations: read' "$deployment")" -eq 1 ||
  fail "website deployment lacks attestation read permission"
if grep -Eq 'cache-(from|to):' "$deployment"; then
  fail "published website build must not restore or save build caches"
fi
test "$(grep -Fc 'gh attestation verify "$temporary/$asset"' "$deployment")" -eq 1 &&
  test "$(grep -Fc -- '--repo "$GITHUB_REPOSITORY"' "$deployment")" -eq 1 &&
  test "$(grep -Fc -- '--signer-workflow "github.com/${GITHUB_REPOSITORY}/.github/workflows/build-bin.yml"' "$deployment")" -eq 1 &&
  test "$(grep -Fc -- '--source-digest "$approved_commit"' "$deployment")" -eq 1 &&
  test "$(grep -Fc -- '--deny-self-hosted-runners' "$deployment")" -eq 1 &&
  test "$(grep -Fc -- '--predicate-type https://slsa.dev/provenance/v1' "$deployment")" -eq 1 ||
  fail "website deployment lacks exact firmware provenance constraints"
if grep -Fq -- '--signer-digest "$approved_commit"' "$deployment"; then
  fail "source commit must not be confused with the signer workflow digest"
fi
grep -Fq '          test "$commit" = "$approved_commit"' "$deployment" &&
  grep -Fq '          test "$tag_commit" = "$approved_commit"' "$deployment" &&
  grep -Fq '            --expected-sha256 "$approved_sha256"' "$deployment" ||
  fail "website deployment must preserve commit and checksum approval gates"
download_line=$(grep -nF '          gh release download ' "$deployment" | cut -d: -f1)
verify_line=$(grep -nF '          gh attestation verify ' "$deployment" | cut -d: -f1)
predicate_line=$(grep -nF '            --predicate-type https://slsa.dev/provenance/v1' "$deployment" | cut -d: -f1)
stage_line=$(grep -nF '          python3 website/scripts/web_release.py stage ' "$deployment" | cut -d: -f1)
test "$verify_line" -eq "$((download_line + 1))" &&
  test "$stage_line" -eq "$((predicate_line + 1))" ||
  fail "firmware provenance must be verified immediately after download and before staging"

printf 'supply-chain checks passed\n'
