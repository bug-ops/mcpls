#!/bin/sh
# Verify that the mcpls binary in a container image reports the workspace version.
# Usage: check-image-version.sh <image>
set -eu

if [ "$#" -ne 1 ]; then
    echo "usage: $0 <image>" >&2
    exit 2
fi

image="$1"

if ! metadata=$(cargo metadata --no-deps --format-version 1); then
    echo "error: cargo metadata failed" >&2
    exit 1
fi

workspace_version=$(printf '%s\n' "$metadata" |
    jq -r '.packages[] | select(.name == "mcpls") | .version')

if [ -z "$workspace_version" ]; then
    echo "error: package mcpls not found in cargo metadata" >&2
    exit 1
fi

expected="mcpls $workspace_version"

if ! actual=$(docker run --rm "$image" --version); then
    echo "error: $image: '--version' failed, expected '$expected'" >&2
    exit 1
fi

if [ "$actual" != "$expected" ]; then
    echo "error: $image: expected '$expected', got '$actual'" >&2
    exit 1
fi

echo "$image reports $actual"
