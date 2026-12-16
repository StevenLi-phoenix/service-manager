#!/bin/bash
# Balatro + Lovely/smods launcher (service id: balatro). Steam must be running.
set -euo pipefail
G="$HOME/Library/Application Support/Steam/steamapps/common/Balatro"
cd "$G"
export DYLD_INSERT_LIBRARIES="$G/liblovely.dylib"
exec ./Balatro.app/Contents/MacOS/love
