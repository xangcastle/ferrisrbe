#!/usr/bin/env bash

set -e

OUTPUT_FILE="$1"

TIMESTAMP=""

if [ -f "bazel-out/volatile-status.txt" ]; then
    TIMESTAMP=$(cat bazel-out/volatile-status.txt 2>/dev/null | grep "^BUILD_TIMESTAMP " | cut -d' ' -f2 || echo "")
fi

if [ -z "$TIMESTAMP" ] && [ -f "bazel-out/stable-status.txt" ]; then
    TIMESTAMP=$(cat bazel-out/stable-status.txt 2>/dev/null | grep "^BUILD_TIMESTAMP " | cut -d' ' -f2 || echo "")
fi

if [ -n "$TIMESTAMP" ]; then
    case "$TIMESTAMP" in
        *T*)
            ;;
        *)
            TIMESTAMP=$(date -u -d "@$TIMESTAMP" +'%Y-%m-%dT%H:%M:%SZ' 2>/dev/null || \
                       date -u -r "$TIMESTAMP" +'%Y-%m-%dT%H:%M:%SZ' 2>/dev/null || \
                       echo "")
            ;;
    esac
fi

if [ -z "$TIMESTAMP" ] || [ "$TIMESTAMP" = "0" ]; then
    TIMESTAMP="1970-01-01T00:00:00Z"
fi

echo -n "$TIMESTAMP" | tr -d '\n\r' > "$OUTPUT_FILE"
