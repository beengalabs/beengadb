#!/bin/sh
# Starts beengad in a container, its data in $BEENGA_DATA (/data by default).
#
# With accounts: put users, cert.pem, key.pem and keys in the data folder
# (made with beengad --add-user, any TLS certificate, beengad --make-keys).
# Passwords are taken only over TLS, and the data file is encrypted.
#
# To try it with no accounts: BEENGA_TRY=1. No passwords and no encryption,
# so publish the port on this machine only: docker run -p 127.0.0.1:4406:4406
set -e
DATA="${BEENGA_DATA:-/data}"
PORT="${BEENGA_PORT:-4406}"
export SERVER_BIND="${SERVER_BIND:-0.0.0.0}"
[ -z "$SERVER_USERS" ] && [ -f "$DATA/users" ] && export SERVER_USERS="$DATA/users"
[ -z "$SERVER_TLS_CERT" ] && [ -f "$DATA/cert.pem" ] && export SERVER_TLS_CERT="$DATA/cert.pem"
[ -z "$SERVER_TLS_KEY" ] && [ -f "$DATA/key.pem" ] && export SERVER_TLS_KEY="$DATA/key.pem"
[ -z "$SERVER_KEYS" ] && [ -f "$DATA/keys" ] && export SERVER_KEYS="$DATA/keys"
if [ -n "$SERVER_USERS" ]; then
    exec beengad "$DATA/beenga" "$PORT"
fi
if [ "$BEENGA_TRY" = "1" ]; then
    echo "beenga-start: BEENGA_TRY=1: no passwords and no encryption. Publish the port on 127.0.0.1 only." >&2
    export SERVER_INSECURE_NETWORK=1
    exec beengad "$DATA/beenga" "$PORT" --insecure
fi
echo "beenga-start: no accounts in $DATA/users. Add them (see README, \"Try it with your app\"), or set BEENGA_TRY=1 to try it on this machine." >&2
exit 1
