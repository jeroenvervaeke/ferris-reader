#!/bin/sh
set -eu

cache=disabled
measurement=direct
record=${FERRIS_TTFR_RECORD:-}
while [ "$#" -gt 0 ]; do
    case "$1" in
        --cache)
            if [ "$#" -lt 2 ]; then
                echo "--cache needs disabled or enabled" >&2
                exit 2
            fi
            cache=$2
            shift 2
            ;;
        --record)
            if [ "$#" -lt 2 ]; then
                echo "--record needs a path" >&2
                exit 2
            fi
            record=$2
            shift 2
            ;;
        --path)
            if [ "$#" -lt 2 ]; then
                echo "--path needs direct or production" >&2
                exit 2
            fi
            measurement=$2
            shift 2
            ;;
        -h|--help)
            echo "usage: $0 [--cache disabled|enabled] [--path direct|production] [--record FILE] [serial-port] [runs]"
            echo "defaults: FERRIS_PORT=/dev/ttyACM1 FERRIS_TTFR_RUNS=5 FERRIS_TTFR_BOOK=/pg30155-images.epub"
            echo "          FERRIS_TTFR_POSITION=9223372127049092105.0"
            echo "          FERRIS_TTFR_RECORD=benchmarks/ttfr/results/<UTC>-xteink-x3-pg30155-images-cache-<mode>.json"
            exit 0
            ;;
        --)
            shift
            break
            ;;
        -*)
            echo "unknown option: $1" >&2
            exit 2
            ;;
        *)
            break
            ;;
    esac
done

if [ "$cache" != "disabled" ] && [ "$cache" != "enabled" ]; then
    echo "--cache needs disabled or enabled" >&2
    exit 2
fi
if [ "$measurement" != "direct" ] && [ "$measurement" != "production" ]; then
    echo "--path needs direct or production" >&2
    exit 2
fi

if [ "$#" -gt 2 ]; then
    echo "usage: $0 [--cache disabled|enabled] [--path direct|production] [--record FILE] [serial-port] [runs]" >&2
    exit 2
fi

port=${1:-${FERRIS_PORT:-/dev/ttyACM1}}
runs=${2:-${FERRIS_TTFR_RUNS:-5}}
book=${FERRIS_TTFR_BOOK:-/pg30155-images.epub}
position=${FERRIS_TTFR_POSITION:-9223372127049092105.0}
script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
repo_dir=$(dirname -- "$script_dir")
if [ -z "$record" ]; then
    recorded_at=$(date -u +%Y-%m-%dT%H%M%SZ)
    suffix=
    if [ "$measurement" = "production" ]; then
        suffix=-production
    fi
    record="benchmarks/ttfr/results/${recorded_at}-xteink-x3-pg30155-images-cache-${cache}${suffix}.json"
fi

production_arg=
if [ "$measurement" = "production" ]; then
    production_arg=--production-path
fi

cd "$repo_dir"
exec cargo run --quiet -p ferris-debug -- \
    --port "$port" --expect-cache "$cache" --book "$book" --position "$position" \
    ${production_arg:+"$production_arg"} --record "$record" ttfr "$runs"
