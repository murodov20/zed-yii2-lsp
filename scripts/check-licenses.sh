#!/usr/bin/env bash
# Fails if any third-party crate (server or Zed extension) has a license
# outside the permissive allow-list. Copyleft (GPL/LGPL/AGPL/MPL...) and
# unknown licenses are rejected. Needs cargo and jq.
set -euo pipefail
cd "$(dirname "$0")/.."

allowed='^(MIT|Apache-2\.0|Apache-2\.0 WITH LLVM-exception|BSD-2-Clause|BSD-3-Clause|0BSD|ISC|Zlib|Unicode-3\.0|Unicode-DFS-2016|Unlicense|CC0-1\.0)$'
status=0
for dir in . zed-extension; do
  # Run outside the loop so a cargo/jq failure stops the script.
  list=$(cd "$dir" && cargo metadata --format-version 1 --locked -q |
    jq -r '[.resolve.nodes[].id] as $ids | .packages[] | select(.source != null)
           | select(.id as $i | $ids | index($i)) | "\(.license // "NONE")|\(.name)"' | sort -u)
  [[ -n "$list" ]] || { echo "no dependency list for $dir" >&2; exit 1; }
  while IFS='|' read -r license name; do
    ok=0
    # An "A OR B" expression is fine when any alternative is allowed;
    # "A AND B" needs every part allowed.
    expr=$(printf '%s' "$license" | tr -d '()' | sed 's#/# OR #g')
    IFS=$'\n'
    for alt in $(printf '%s' "$expr" | sed 's/ OR /\n/g'); do
      all=1
      for part in $(printf '%s' "$alt" | sed 's/ AND /\n/g'); do
        [[ "$part" =~ $allowed ]] || all=0
      done
      [[ $all == 1 ]] && ok=1
    done
    unset IFS
    if [[ $ok == 0 ]]; then
      echo "not allowed: $name ($license) in $dir" >&2
      status=1
    fi
  done <<< "$list"
done
[[ $status == 0 ]] && echo "all third-party licenses are permissive"
exit $status
