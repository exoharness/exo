#!/bin/bash
# Fails if the state disk stops accepting writes or the bridge stops listening.
set -euo pipefail
mountpoint -q /var/lib/exo
touch /var/lib/exo/.health
sync /var/lib/exo/.health
pgrep -f 'VSOCK-LISTEN:3' > /dev/null
