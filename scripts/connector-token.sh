#!/usr/bin/env bash
# Make a connector token. The token goes to the clipboard and is never printed;
# only its hash is shown, which is what the settings file needs.
set -euo pipefail

if command -v pbcopy >/dev/null; then
  copy=(pbcopy)
elif command -v wl-copy >/dev/null; then
  copy=(wl-copy)
else
  echo "No clipboard tool found (pbcopy or wl-copy). Run this on your own computer." >&2
  exit 1
fi

token="cnr_$(openssl rand -base64 32 | tr '+/' '-_' | tr -d '=\n')"
hash="$(printf '%s' "$token" | openssl dgst -sha256 -r | cut -d' ' -f1)"
printf '%s' "$token" | "${copy[@]}"
unset token

cat <<EOF
The token is on your clipboard. Paste it only into the client's secret field.
Then clear the clipboard: printf '' | ${copy[0]}

"token_sha256": "$hash"
EOF
