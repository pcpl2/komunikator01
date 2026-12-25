#!/usr/bin/env bash
# Wpisuje klucz publiczny wydań do crates/client-win/release-key.pub, tylko w kopii roboczej.
# Wbudowują go program (sprawdza aktualizacje) i serwer (sprawdza przysłane wydania). Kolejność:
# wyliczony z sekretu RELEASE_SIGNING_KEY, ze zmiennej repozytorium RELEASE_PUBLIC_KEY (klucz
# tajny offline) albo plik z repozytorium. Same zera wyłączają aktualizacje: stop.
set -euo pipefail

pub=crates/client-win/release-key.pub
if [ -n "${RELEASE_SIGNING_KEY:-}" ]; then
  cargo build --locked --release -p release
  key="$RUNNER_TEMP/release.key"
  trap 'rm -f "$key"' EXIT
  (umask 077 && printf '%s\n' "$RELEASE_SIGNING_KEY" > "$key")
  public=$(target/release/komunikator-release public --key "$key" | tr -d '\r')
  source="sekret RELEASE_SIGNING_KEY"
elif [ -n "${RELEASE_PUBLIC_KEY:-}" ]; then
  public=$(printf '%s' "$RELEASE_PUBLIC_KEY" | tr -d '[:space:]' | tr 'A-F' 'a-f')
  source="zmienna RELEASE_PUBLIC_KEY"
else
  public=$(tr -d '\r' < "$pub" | grep -v '^#' | grep -m1 -E '^[0-9a-fA-F]{64}$' || true)
  source="plik $pub"
fi
if ! printf '%s' "$public" | grep -qE '^[0-9a-f]{64}$'; then
  echo "::error::Klucz publiczny z: $source nie ma postaci 64 znaków szesnastkowych."
  exit 1
fi
if [ "$public" = "$(printf '0%.0s' {1..64})" ]; then
  echo "::error::Brak klucza wydań: dodaj sekret RELEASE_SIGNING_KEY (albo zmienną RELEASE_PUBLIC_KEY). Klucz z samych zer wyłącza aktualizacje."
  exit 1
fi
printf '# Klucz publiczny wydań, wpisany przez workflow (%s).\n%s\n' "$source" "$public" > "$pub"
echo "Klucz publiczny wydań: $public ($source)"
