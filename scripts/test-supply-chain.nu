#!/usr/bin/env nu

def fail [message: string] {
  error make {msg: $"supply-chain check failed: ($message)"}
}

def check [condition: bool, message: string] {
  if not $condition { fail $message }
}

def named-step [job: record, name: string] {
  let matches = ($job.steps | where {|step| ($step | get -o name | default "") == $name })
  check (($matches | length) == 1) $"missing step: ($name)"
  $matches.0
}

def run-lines [run: string] {
  $run | lines | each { str trim } | where {|line| not ($line | is-empty) }
}

cd ($env.FILE_PWD | path dirname)

check ((run-lines "  first\n\tsecond\n") == [first second]) "run-command normalization broke"

let workflow_paths = (glob .github/workflows/*.yml | each { into string })
for path in $workflow_paths {
  let workflow = (open $path)
  let source = (open --raw $path)

  for row in ($workflow.jobs | transpose name job) {
    check (($row.job | get runs-on) == "ubuntu-24.04") $"($path) has an unpinned runner"

    for action in $row.job.steps {
      let uses = ($action | get -o uses | default null)
      if $uses != null and not ($uses | str starts-with "./") {
        check ($uses =~ '@[0-9a-fA-F]{40}$') $"($path) has a mutable action: ($uses)"
      }
    }
  }

  for action_line in ($source | lines | where {|line| $line =~ '^\s*(?:-\s*)?uses:' }) {
    check ($action_line =~ '@[0-9a-fA-F]{40}\s+#\s+\S+') $"($path) has an undocumented action pin"
  }
}

for toolchain in [rust-toolchain.toml firmware/rust-toolchain.toml] {
  let channels = (open --raw $toolchain | lines | where {|line| $line =~ '^channel = ' })
  check ($channels == ['channel = "1.97.1"']) $"($toolchain) must select Rust 1.97.1 exactly"
}

let fuzz = (open .github/workflows/fuzz.yml)
let fuzz_job = $fuzz.jobs.fuzz
let fuzz_readme = (open --raw fuzz/README.md)
let fuzz_source = (open --raw .github/workflows/fuzz.yml)
for source in [$fuzz_source $fuzz_readme] {
  check (not ($source | str replace --all "nightly-2026-08-01" "" | str contains "nightly")) "fuzzing contains another nightly"
}
check ($fuzz_job.env.RUSTUP_TOOLCHAIN == "nightly-2026-08-01") "fuzz environment has the wrong nightly"
let rust_toolchain = ($fuzz_job.steps | where {|action| ($action | get -o uses | default "") | str starts-with "dtolnay/rust-toolchain@" })
check (($rust_toolchain | length) == 1 and $rust_toolchain.0.with.toolchain == "nightly-2026-08-01") "fuzz action has the wrong nightly"
check ((named-step $fuzz_job "Fuzz").run | str contains "cargo +nightly-2026-08-01 fuzz run") "fuzz command has the wrong nightly"

let dockerfiles = ([...(glob **/Dockerfile) ...(glob **/Dockerfile.*)] | each { into string } | uniq | where {|path| not (($path | path split) | any {|part| $part == "target" }) })
check (not ($dockerfiles | is-empty)) "no Dockerfile found"
for dockerfile in $dockerfiles {
  for from in (open --raw $dockerfile | lines | where {|line| $line =~ '(?i)^\s*FROM\s+' }) {
    let image = ($from | split row --regex '\s+' | where {|part| not ($part =~ '^(?i:FROM)$|^--platform=') } | first)
    check ($image =~ ':[^@\s]+@sha256:[0-9a-fA-F]{64}$') $"($dockerfile) has an unpinned base: ($image)"
  }
}

let website_dockerfile = (open --raw website/Dockerfile)
let website_bases = ($website_dockerfile | lines | each { str trim })
for base in [
  "FROM rust:1.97.1-slim-bookworm@sha256:2775a09d208ff0d7c1f50490c45b62db929e87ba1dcbc3f2132ac71a704bcdd3 AS builder"
  "FROM debian:bookworm-slim@sha256:abd67ffcfa541b485a3dff59865ab629aa048a6c613e639d36e7456b0b229241"
] {
  check ($base in $website_bases) "website Docker bases differ from reviewed pins"
}
check (not ($website_dockerfile | str contains "public/firmware")) "the website image must not bake in a firmware bundle"
check ("public/firmware" in (open --raw website/.dockerignore | lines)) "a local firmware bundle must stay out of the image context"

for path in $workflow_paths {
  for row in ((open $path).jobs | transpose name job) {
    for action in $row.job.steps {
      let tools = ($action | get -o with.tool | default null)
      if $tools != null {
        for tool in ($tools | split row "," | each { str trim }) {
          check ($tool =~ '^[^@]+@\d+(?:\.\d+)+$') $"unversioned installed tool: ($tool)"
        }
      }
    }
  }
}

let install_files = ([...(glob **/*.md) ...(glob **/*.sh) ...(glob **/Dockerfile) ...(glob **/Dockerfile.*)] | each { into string } | uniq | where {|path| not (($path | path split) | any {|part| $part in [.git target] }) })
for path in $install_files {
  for line in (open --raw $path | lines | where {|line| $line | str contains "cargo install" }) {
    check ($line =~ '--version\s+=?\d+(?:\.\d+)+') $"($path) has an unversioned cargo install"
  }
}

let ci = (open .github/workflows/ci.yml)
let nu_install = (run-lines (named-step $ci.jobs.host "Install Nushell").run)
for command in [
  "curl --fail --location --silent --show-error --output /tmp/nu.tar.gz \\"
  "https://github.com/nushell/nushell/releases/download/0.114.1/nu-0.114.1-x86_64-unknown-linux-musl.tar.gz"
  'echo "ce3a1c5a07c784098b5675224a165e73a45f0f720a8392791d7c3a5b4720255e  /tmp/nu.tar.gz" | sha256sum --check'
  "tar --extract --gzip --file /tmp/nu.tar.gz --directory /tmp"
  'echo "/tmp/nu-0.114.1-x86_64-unknown-linux-musl" >> "$GITHUB_PATH"'
] {
  check ($command in $nu_install) $"Nushell install changed: ($command)"
}

let publisher = (open .github/workflows/build-bin.yml)
let publisher_source = (open --raw .github/workflows/build-bin.yml)
let prepare = $publisher.jobs.prepare
let release = $publisher.jobs.release
check ($prepare.permissions == {contents: read}) "prepare job permissions changed"
check ($release.permissions == {contents: write, id-token: write, attestations: write}) "release job permissions changed"
check (not ($publisher_source =~ 'rust-cache|actions/cache|cache-(?:from|to):|restore-keys:|install-action|cargo-binstall|binstall|(?:^|[^\w-])just(?:[^\w-]|$)')) "firmware publisher must not use caches or external installers"

let release_app = (named-step $prepare "Create release app token")
check ($release_app.uses == "actions/create-github-app-token@bcd2ba49218906704ab6c1aa796996da409d3eb1") "release app token action changed"
check (($release_app | get id) == "release-app") "release app token step ID changed"
check (($release_app.with | get client-id) == '${{ secrets.RELEASE_APP_CLIENT_ID }}') "release app client ID changed"
check (($release_app.with | get private-key) == '${{ secrets.RELEASE_APP_PRIVATE_KEY }}') "release app private key changed"
check (($release_app.with | get permission-contents) == "write") "release app lacks contents write permission"
check (($release_app.with | get permission-pull-requests) == "write") "release app lacks pull request write permission"
let prepare_checkout = ($prepare.steps | where {|action| ($action | get -o uses | default "") == "actions/checkout@11d5960a326750d5838078e36cf38b85af677262" })
check (($prepare_checkout | length) == 1 and ($prepare_checkout.0.with | get token) == '${{ steps.release-app.outputs.token }}') "prepare checkout must use the release app token"
let release_pr = (named-step $prepare "Open release PR")
check ($release_pr.uses == "peter-evans/create-pull-request@5f6978faf089d4d20b00c7766989d076bb2fc7f1") "release PR action changed"
check (($release_pr.with | get token) == '${{ steps.release-app.outputs.token }}') "release PR must use the release app token"
check (($release_pr.with | get sign-commits) == true) "release PR commits must be signed"
check (($release_pr.with | get branch) == 'release/v${{ steps.version.outputs.version }}') "release PR branch changed"
check (($release_pr.with | get add-paths | lines) == [Cargo.toml Cargo.lock firmware/Cargo.toml firmware/Cargo.lock CHANGELOG.md]) "release PR file set changed"

let prepare_tools = (run-lines (named-step $prepare "Install git-cliff").run)
let release_tools = (run-lines (named-step $release "Install release tools").run)
for pin in [
  "https://github.com/orhun/git-cliff/releases/download/v2.13.1/git-cliff-2.13.1-x86_64-unknown-linux-musl.tar.gz \\"
  "200d2535da6d9703f3bcc8a4d159c3b55eacdb01cf2148c55b3eee9dd04d5249"
] {
  check (($prepare_tools | any {|line| $line | str contains $pin }) and ($release_tools | any {|line| $line | str contains $pin })) "git-cliff pin changed"
}
for pin in [
  "https://github.com/EmbarkStudios/cargo-about/releases/download/0.9.2/cargo-about-0.9.2-x86_64-unknown-linux-musl.tar.gz \\"
  "9099a59e820c38a68b9d65f300662a567d56562f9a10f6aa4c7e86c17c2566af"
] {
  check ($release_tools | any {|line| $line | str contains $pin }) "cargo-about pin changed"
}

check ("test ! -e target" in $release_tools and "test ! -e firmware/target" in $release_tools) "release must start with clean output directories"
check ("cargo install espflash --version =4.5.0 --locked" in $release_tools) "espflash install changed"

let generated = (run-lines (named-step $release "Generate release files").run)
check ('git-cliff --unreleased --tag "v$VERSION" --strip header --output RELEASE_NOTES.md' in $generated) "release-notes generation changed"
check ("cargo about generate --fail --locked --manifest-path firmware/Cargo.toml \\" in $generated) "cargo-about generation changed"
check ("--output-file THIRD_PARTY_LICENSES.html about.hbs" in $generated) "cargo-about output changed"

let build = (run-lines (named-step $release "Build X3 and X4 app binaries").run)
for command in [
  "(cd firmware && cargo build --locked --release)"
  "mkdir -p target"
  "espflash save-image --chip esp32c3 --flash-size 16mb --partition-table firmware/partitions.csv --target-app-partition app0 firmware/target/riscv32imc-unknown-none-elf/release/ferris-firmware target/ferris-reader-x3.bin"
  "cp target/ferris-reader-x3.bin target/ferris-reader-x4.bin"
] {
  check ($command in $build) $"firmware build command changed: ($command)"
}
check ("cd firmware && cargo build --locked --release" in (open --raw justfile | lines | each { str trim })) "just bin must build with the lockfile"

let release_steps = $release.steps
let install = (named-step $release "Install release tools")
let build_step = (named-step $release "Build X3 and X4 app binaries")
let attest = (named-step $release "Attest app binary provenance")
let publish = (named-step $release "Publish release")
check ($attest.uses == "actions/attest-build-provenance@43d14bc2b83dec42d39ecae14e916627a18bb661") "provenance action changed"
check ($attest.if == "steps.version.outputs.release == 'true' && github.event.repository.visibility == 'public'") "provenance must only run for public repositories"
check (($attest.with | get subject-path) == "target/ferris-reader-*.bin") "provenance subjects changed"
let objects = (named-step $release "Publish release to the object store")
let ordered = [$install $build_step $attest $publish $objects] | each {|wanted| $release_steps | enumerate | where {|row| $row.item == $wanted } | get 0.index }
check ($ordered == ($ordered | sort)) "firmware must be built, attested, released, then published to the object store"
let publish_lines = (run-lines $publish.run)
for command in [
  'gh release create "v$VERSION" \'
  "target/ferris-reader-x3.bin \\"
  "target/ferris-reader-x4.bin \\"
  "RELEASE_NOTES.md LICENSE THIRD_PARTY_LICENSES.html \\"
  '--target "$GITHUB_SHA" \'
  '--notes-file RELEASE_NOTES.md \'
  "args+=(--prerelease --latest=false)"
] {
  check ($command in $publish_lines) $"firmware release command changed: ($command)"
}

let deployment = (open .github/workflows/docker.yml)
let deployment_source = (open --raw .github/workflows/docker.yml)
let deploy_job = ($deployment.jobs | get build-and-push)
check (not ($deployment_source =~ 'cache-(?:from|to):')) "website deployment must not use build caches"
check (($deploy_job.permissions | get -o attestations) == null) "website deployment no longer verifies attestations"
for banned in ["web_release.py stage" "gh release download" "gh attestation verify" "firmware_release_tag"] {
  check (not ($deployment_source | str contains $banned)) $"the website image must not bundle firmware: ($banned)"
}
check ((named-step $deploy_job "Smoke-test website image").run | str contains "website/scripts/test_container.sh") "website smoke test changed"

let object_store = (run-lines (named-step $release "Publish release to the object store").run)
for command in [
  "export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
  "python3 website/scripts/web_release.py stage \\"
  'target/ferris-reader-x3.bin "$bundle" \'
  '--version "v$VERSION" \'
  '--commit "$GITHUB_SHA"'
  'cp target/ferris-reader-x4.bin RELEASE_NOTES.md LICENSE THIRD_PARTY_LICENSES.html "$bundle"'
  "(umask 077 && printf '%s\\n' \"$SIGNING_KEY\" > \"$signing_key\")"
  'openssl pkeyutl -sign -inkey "$signing_key" -rawin \'
  '-in "$bundle/release.json" -out "$RUNNER_TEMP/release.sig"'
  'cat "$bundle/release.json" >> "$bundle/release.signed"'
  'aws s3 cp --endpoint-url "$S3_ENDPOINT" --no-progress --recursive \'
  '"$bundle" "s3://$S3_BUCKET/$S3_PREFIX/v$VERSION/"'
  'if [[ "$VERSION" == *-* ]]; then'
  '"$bundle/release.signed" "s3://$S3_BUCKET/$S3_PREFIX/latest/release.signed"'
] {
  check ($command in $object_store) $"object store publish changed: ($command)"
}

# The release key never reaches the workspace, and the step runs on a PATH no
# earlier step can write to.
let path_index = ($object_store | enumerate | where {|row| $row.item == "export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" } | get -o 0.index)
check ($path_index == 1) "the credentialed step must reset PATH before running anything"
check ($object_store | any {|line| $line == "trap 'rm -f \"$signing_key\"' EXIT" }) "the signing key must be removed when the step ends"
check (($object_store | where {|line| $line | str contains "$SIGNING_KEY" } | length) == 1) "the signing key must be written exactly once"

# Promotion is one signed object, written last and never for a prerelease.
let versioned_index = ($object_store | enumerate | where {|row| $row.item == '"$bundle" "s3://$S3_BUCKET/$S3_PREFIX/v$VERSION/"' } | get -o 0.index)
let guard_index = ($object_store | enumerate | where {|row| $row.item == 'if [[ "$VERSION" == *-* ]]; then' } | get -o 0.index)
let pointer_index = ($object_store | enumerate | where {|row| $row.item == '"$bundle/release.signed" "s3://$S3_BUCKET/$S3_PREFIX/latest/release.signed"' } | get -o 0.index)
check ($versioned_index != null and $guard_index != null and $pointer_index != null) "object store publish lost a step"
check ($versioned_index < $guard_index and $guard_index < $pointer_index) "a prerelease must not be promoted to latest"
check (($object_store | get ($guard_index + 1)) == "exit") "the prerelease guard must stop the step"
check (($object_store | where {|line| $line | str contains "latest" } | length) == 1) "latest must be written exactly once"
print "supply-chain checks passed"
