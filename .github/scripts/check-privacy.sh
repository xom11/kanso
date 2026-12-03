#!/usr/bin/env bash
# Scan all git-tracked files for accidental private identifiers:
# RFC1918 / Tailscale CGNAT IPs, consumer emails, local home/volume paths, and secret keys/tokens.
set -euo pipefail
export LC_ALL=C

cd "$(dirname "$0")/../.."

# Exclude the guard script itself so regex definitions never self-trigger.
files=$(git ls-files | grep -v '^\.github/scripts/check-privacy\.sh$' || true)
[ -n "$files" ] || exit 0

status=0
while IFS= read -r file; do
  [ -f "$file" ] || continue
  if ! awk '
    {
      padded = " " $0 " "

      # RFC1918 LAN IPv4
      if (padded ~ /[^0-9.]192\.168\.[0-9][0-9]*\.[0-9][0-9]*/ ||
          padded ~ /[^0-9.]10\.[0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*/ ||
          padded ~ /[^0-9.]172\.(1[6-9]|2[0-9]|3[01])\.[0-9][0-9]*\.[0-9][0-9]*/) {
        printf "ERROR %s:%d: private RFC1918 IP address\n", FILENAME, FNR > "/dev/stderr"
        bad = 1
      }

      # Tailscale / CGNAT 100.64.0.0/10 IPv4
      if (padded ~ /[^0-9.]100\.(6[4-9]|[7-9][0-9]|1[0-1][0-9]|12[0-7])\.[0-9][0-9]*\.[0-9][0-9]*/) {
        printf "ERROR %s:%d: CGNAT/Tailscale IP address\n", FILENAME, FNR > "/dev/stderr"
        bad = 1
      }

      # Consumer personal email addresses
      if (padded ~ /[A-Za-z0-9._%+-]+@(gmail|googlemail|outlook|hotmail|live|yahoo|icloud|proton|protonmail)\./) {
        printf "ERROR %s:%d: personal consumer email address\n", FILENAME, FNR > "/dev/stderr"
        bad = 1
      }

      # Local macOS/Linux user home or mounted volume paths
      if (padded ~ /\/Users\/[A-Za-z0-9._-]+\// ||
          padded ~ /\/home\/[A-Za-z0-9._-]+\// ||
          padded ~ /\/Volumes\/[A-Za-z0-9._-]+/) {
        printf "ERROR %s:%d: local machine filesystem path\n", FILENAME, FNR > "/dev/stderr"
        bad = 1
      }

      # Private keys and tokens
      if (padded ~ /AGE-SECRET-KEY-1[0-9A-Z]+/ ||
          padded ~ /-----BEGIN .*PRIVATE KEY-----/ ||
          padded ~ /(ghp|gho|ghu|ghs)_[A-Za-z0-9_]+/ ||
          padded ~ /(PrivateKey|PresharedKey)[ \t]*=[ \t]*[A-Za-z0-9+\/]+=/) {
        printf "ERROR %s:%d: secret key or token material\n", FILENAME, FNR > "/dev/stderr"
        bad = 1
      }
    }
    END { exit bad ? 1 : 0 }
  ' "$file"; then
    status=1
  fi
done <<<"$files"

exit "$status"
