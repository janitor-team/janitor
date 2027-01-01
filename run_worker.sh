#!/bin/bash -e

WD=$(realpath $(dirname $0))

export SBUILD_CONFIG=${SBUILD_CONFIG:-$WD/sbuildrc}

exec janitor-worker --tee "$@"
