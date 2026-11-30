#!/usr/bin/env bash
# Differential tests: the Python cswap against the Rust cswap, in a container.
#
#   tests/differential/run.sh [-k NAME] [-v] [--keep]
#
# PY_SRC names the Python checkout (default ../claude-swap next to this repo);
# it is mounted read-only. Build outputs and the Python venv go to
# target/differential/ in this repo. The tests themselves run with no network:
# both implementations talk only to the loopback fake API.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
py_src="${PY_SRC:-$(cd "$repo/.." && pwd)/claude-swap}"
engine="${CONTAINER_ENGINE:-$(command -v podman || command -v docker)}"
image=cswap-differential
work="$repo/target/differential"
mkdir -p "$work"

"$engine" build -q -t "$image" -f "$here/Containerfile" "$here" >/dev/null

common=(--rm --user "$(id -u):$(id -g)"
  -v "$repo:/src:Z" -v "$py_src:/pysrc:ro,Z" -v "$work:/work:Z"
  -e HOME=/work/home -e CARGO_HOME=/work/cargo -e CARGO_TARGET_DIR=/work/target
  -e UV_CACHE_DIR=/work/uv-cache -e UV_PYTHON_DOWNLOADS=never -e DIFF_TMP=/work
  -w /src "$image")

# Setup, with network: build the Rust cswap with the test origin override, and
# install the Python cswap from a copy of its checkout (the build writes into
# its source tree).
"$engine" run "${common[@]}" bash -euc '
  mkdir -p /work/home
  cargo build -q -p cswap --features test-api-origin
  rm -rf /work/pysrc && mkdir /work/pysrc
  tar -C /pysrc --exclude=.venv --exclude=.git --exclude=__pycache__ -cf - . | tar -C /work/pysrc -xf -
  [ -x /work/py/bin/python ] || uv venv -q --python python3 /work/py
  uv pip install -q --python /work/py/bin/python --reinstall-package claude-swap /work/pysrc
'

# The tests, without network.
"$engine" run --network none "${common[@]}" python3 /src/tests/differential/difftest.py "$@"
