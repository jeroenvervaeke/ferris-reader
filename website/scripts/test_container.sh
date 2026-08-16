#!/bin/sh
set -eu

site=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
temporary=$(mktemp -d)
context="$temporary/context"
image="ferris-reader-website-smoke-$$"
container=

cleanup() {
    if [ -n "$container" ]; then
        docker rm -f "$container" >/dev/null 2>&1 || true
    fi
    docker image rm "$image" >/dev/null 2>&1 || true
    rm -r -- "$temporary"
}
trap cleanup EXIT INT TERM

mkdir "$context"
tar -C "$site" --exclude=target --exclude=scripts/__pycache__ \
    -cf "$temporary/context.tar" .
tar -C "$context" -xf "$temporary/context.tar"
if [ "${1:-}" = "--fixture" ]; then
    python3 "$site/scripts/test_web_release.py" fixture "$context/public/firmware"
else
    python3 "$site/scripts/web_release.py" check "$context/public/firmware"
fi
mkdir "$temporary/bundle"
cp "$context/public/firmware/release.json" "$temporary/bundle/release.json"
cp "$context/public/firmware/ferris-reader-x3.bin" "$temporary/bundle/ferris-reader-x3.bin"

python3 "$site/scripts/test_web_release.py" old-schema "$context/public/firmware"
if docker build --target release-files "$context" >"$temporary/old-schema.log" 2>&1; then
    echo "Docker accepted a stale firmware manifest" >&2
    exit 1
fi

cp "$temporary/bundle/release.json" "$context/public/firmware/release.json"
cp "$temporary/bundle/ferris-reader-x3.bin" "$context/public/firmware/ferris-reader-x3.bin"
python3 "$site/scripts/test_web_release.py" mismatch "$context/public/firmware"
if docker build --target release-files "$context" >"$temporary/mismatch.log" 2>&1; then
    echo "Docker accepted a mismatched firmware image" >&2
    exit 1
fi

cp "$temporary/bundle/release.json" "$context/public/firmware/release.json"
cp "$temporary/bundle/ferris-reader-x3.bin" "$context/public/firmware/ferris-reader-x3.bin"
docker build -t "$image" "$context"
container=$(docker run -d -p 127.0.0.1::8080 "$image")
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

csp=$(curl -fsSI "http://127.0.0.1:$port/" \
    | tr -d '\r' \
    | sed -n 's/^content-security-policy: //Ip')
expected_csp="default-src 'none'; base-uri 'none'; connect-src 'self'; font-src 'self'; form-action 'none'; frame-ancestors 'none'; img-src 'self' data:; object-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'"
if [ "$csp" != "$expected_csp" ]; then
    echo "Website did not serve the strict Content-Security-Policy" >&2
    exit 1
fi

for path in / /app.js /flasher.js \
    /wasm/ferris_reader_web_flasher.js \
    /wasm/ferris_reader_web_flasher_bg.wasm \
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
