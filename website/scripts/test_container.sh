#!/bin/sh
set -eu

# Smoke-tests the published image. The firmware bundle is no longer baked in,
# so the two build-time rejection cases this script used to prove now live
# where the checks moved to: scripts/test_web_release.py covers what the
# publisher refuses to stage, and the server's Rust tests cover what it
# refuses to serve from the object store.

site=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
root=$(CDPATH= cd -- "$site/.." && pwd)
temporary=$(mktemp -d)
context="$temporary/context"
image="ferris-reader-website-smoke-$$"
containers=

cleanup() {
    for container in $containers; do
        docker rm -f "$container" >/dev/null 2>&1 || true
    done
    docker image rm "$image" >/dev/null 2>&1 || true
    rm -r -- "$temporary"
}
trap cleanup EXIT INT TERM

start() {
    container=$(docker run -d -p 127.0.0.1::8080 "$@" "$image")
    containers="$containers $container"
    address=$(docker port "$container" 8080/tcp)
    port=${address##*:}
    attempt=0
    until curl -fsS "http://127.0.0.1:$port/" >/dev/null; do
        attempt=$((attempt + 1))
        if [ "$attempt" -ge 30 ]; then
            docker logs "$container" >&2
            echo "Website container did not become ready" >&2
            exit 1
        fi
        sleep 1
    done
}

status() {
    curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$port$1"
}

# The image builds from the repository root: the live emulator's wasm crate
# path-depends on crates/ (see website/Dockerfile and the root .dockerignore).
mkdir "$context"
tar -C "$root" --exclude=website/target --exclude=scripts/__pycache__ \
    --exclude=website/public/firmware --exclude=website/.env \
    -cf "$temporary/context.tar" Cargo.toml Cargo.lock crates testdata/books website
tar -C "$context" -xf "$temporary/context.tar"
docker build -t "$image" -f "$context/website/Dockerfile" "$context"

# A staged local bundle is served straight from the image directory, which is
# the path a developer runs against.
mkdir "$temporary/local"
python3 "$site/scripts/test_web_release.py" fixture "$temporary/local/firmware"
chmod -R a+rX "$temporary/local"
start -v "$temporary/local/firmware:/app/public/firmware:ro"

csp=$(curl -fsSI "http://127.0.0.1:$port/" \
    | tr -d '\r' \
    | sed -n 's/^content-security-policy: //Ip')
expected_csp="default-src 'none'; base-uri 'none'; connect-src 'self'; font-src 'self'; form-action 'none'; frame-ancestors 'none'; img-src 'self' data:; object-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'"
if [ "$csp" != "$expected_csp" ]; then
    echo "Website did not serve the strict Content-Security-Policy" >&2
    exit 1
fi

for path in / /app.js /emulator.js /flasher.js \
    /wasm/ferris_reader_web_flasher.js \
    /wasm/ferris_reader_web_flasher_bg.wasm \
    /wasm/ferris_reader_web_emulator.js \
    /wasm/ferris_reader_web_emulator_bg.wasm \
    /library/pg30155-images.epub \
    /firmware/release.json; do
    cache_control=$(curl -fsSI "http://127.0.0.1:$port$path" \
        | tr -d '\r' \
        | sed -n 's/^cache-control: //Ip')
    if [ "$cache_control" != no-store ]; then
        echo "Website did not disable caching for $path" >&2
        exit 1
    fi
done

mkdir "$temporary/fetched"
curl -fsS "http://127.0.0.1:$port/firmware/release.json" \
    -o "$temporary/fetched/release.json"
digest=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["sha256"])' \
    "$temporary/fetched/release.json")
curl -fsS "http://127.0.0.1:$port/firmware/ferris-reader-x3.bin?sha256=$digest" \
    -o "$temporary/fetched/ferris-reader-x3.bin"
python3 "$site/scripts/web_release.py" check "$temporary/fetched"

# A configured object store takes over both installer downloads. An unreachable
# store must report a bad gateway, never fall back to something baked into the
# image and never serve a 404 the installer would read as a missing release.
start -e S3_ENDPOINT=http://127.0.0.1:1 -e S3_BUCKET=releases \
    -e S3_ACCESS_KEY_ID=key -e S3_SECRET_ACCESS_KEY=secret
for path in /firmware/release.json /firmware/ferris-reader-x3.bin; do
    code=$(status "$path")
    if [ "$code" != 502 ]; then
        echo "Website answered $code for $path with an unreachable object store" >&2
        exit 1
    fi
done

# Neither an object store nor a staged bundle means the firmware routes would
# answer 404 for ever while the site itself kept returning 200, which no
# liveness probe would catch. It has to be fatal instead.
code=0
timeout 30 docker run --rm "$image" >"$temporary/unconfigured.log" 2>&1 || code=$?
if [ "$code" -eq 0 ] || [ "$code" -eq 124 ]; then
    echo "Website started with no object store and no staged bundle" >&2
    exit 1
fi
if ! grep -q 'no S3_ENDPOINT is configured and there is no staged bundle' \
    "$temporary/unconfigured.log"; then
    echo "Website exited for the wrong reason:" >&2
    cat "$temporary/unconfigured.log" >&2
    exit 1
fi

# A half-configured object store is a deployment mistake, not a reason to serve
# the wrong firmware. The timeout keeps a regression here a failure rather than
# a hung job, and the log has to name the missing setting so that this cannot
# pass on some unrelated startup failure.
code=0
timeout 30 docker run --rm -e S3_BUCKET=releases "$image" \
    >"$temporary/misconfigured.log" 2>&1 || code=$?
if [ "$code" -eq 0 ]; then
    echo "Website started with an incomplete object store configuration" >&2
    exit 1
fi
if [ "$code" -eq 124 ]; then
    echo "Website did not exit on an incomplete object store configuration" >&2
    exit 1
fi
if ! grep -q 'S3_BUCKET is set but S3_ENDPOINT is missing' "$temporary/misconfigured.log"; then
    echo "Website exited for the wrong reason:" >&2
    cat "$temporary/misconfigured.log" >&2
    exit 1
fi
