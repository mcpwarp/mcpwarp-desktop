#!/bin/sh
# Checks a THIRD-PARTY-NOTICES.txt taken from a built bundle: there, not
# empty, and with every section line of scripts/notices/sections.txt (the
# list scripts/notices.mjs writes them from). For the release workflow:
# each problem is printed as an ::error:: line, then the exit status is 1.
#
#   scripts/check-notices.sh <file> <what it was taken from>
set -u

file=${1:?usage: check-notices.sh <file> <what it was taken from>}
where=${2:?usage: check-notices.sh <file> <what it was taken from>}
sections="$(dirname "$0")/notices/sections.txt"

if [ ! -s "$sections" ]; then
  echo "::error::$where: $sections is missing"
  exit 1
fi
if [ ! -s "$file" ]; then
  echo "::error::$where: THIRD-PARTY-NOTICES.txt is missing or empty"
  exit 1
fi
bad=0
while IFS= read -r section; do
  if ! grep -qxF "== $section ==" "$file"; then
    echo "::error::$where: THIRD-PARTY-NOTICES.txt has no \"== $section ==\" section"
    bad=1
  fi
done <"$sections"
[ "$bad" = 1 ] || echo "$where: THIRD-PARTY-NOTICES.txt ($(wc -c <"$file" | tr -d ' ') bytes) has every section"
exit "$bad"
