#!/usr/bin/env bash
# Lists what an AppImage carries that our build didn't make, for the release
# asset <AppImage>.sources.txt (docs/RELEASING.md, "Third-party notices"):
# the AppImage runtime and launcher it was built with, and each Ubuntu
# package it takes files from, with its source package and a Launchpad link
# for exactly that source version. Runs on the machine that built the
# AppImage: linuxdeploy copied the files from this system, so its dpkg
# database knows their packages.
#
#   scripts/appimage-sources.sh <squashfs-root> <AppImage> <list to write>
#
# Every other file must belong to exactly one package (by its name and the
# end of its path), from the Ubuntu archive; each problem is printed as an
# ::error:: line, then the exit status is 1. A package without its copyright
# file in the AppImage gets a ::warning:: line. DPKG_ADMINDIR (as for dpkg)
# picks another dpkg database.
set -euo pipefail

# The runtime build (--appimage-version) scripts/notices/appimage.txt and the
# runtime licences beside it describe. Tauri downloads type2-runtime's moving
# "continuous" build; a new one may link other libraries or versions.
expected_runtime=https://github.com/AppImage/type2-runtime/commit/fedfad5

usage="usage: appimage-sources.sh <squashfs-root> <AppImage> <list to write>"
root=${1:?$usage}
appimage=${2:?$usage}
list=${3:?$usage}
name=${appimage##*/}
outdir=$(cd "$(dirname "$list")" && pwd) || { echo "::error::$name: no folder for $list"; exit 1; }
out="$outdir/${list##*/}"
admindir=${DPKG_ADMINDIR:-/var/lib/dpkg}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# Not ours to list: the app and its resources, AppImage plumbing (AppRun is
# linuxdeploy's hook script, AppRun.wrapped is listed below), the copyright
# files, and the caches and compiled schemas the GTK plugin generates.
# Links point at files listed anyway.
(cd "$root" && find . -type f \
  ! -path ./AppRun ! -path ./AppRun.wrapped ! -path './apprun-hooks/*' \
  ! -path ./mcpwarp.desktop ! -path ./mcpwarp.png \
  ! -path ./usr/bin/mcpwarp ! -path './usr/lib/mcpwarp/*' \
  ! -path ./usr/share/applications/mcpwarp.desktop ! -path './usr/share/icons/hicolor/*/apps/mcpwarp.*' \
  ! -path './usr/share/doc/*' \
  ! -name loaders.cache ! -name giomodule.cache ! -name immodules.cache ! -name gschemas.compiled \
  | sed 's|^\./||' | LC_ALL=C sort) >"$work/files"

# Paths whose file on disk is not the package's own.
dpkg-divert --admindir "$admindir" --list | sed -n 's/^.*diversion of \(.*\) to .*$/\1/p' >"$work/diverted"

multiarch=$(dpkg-architecture -qDEB_HOST_MULTIARCH)

# One pass over every package's file list: per AppImage file, the package
# whose path has the same name and ends most like the file's place in the
# AppImage; for a file right in the AppImage's usr/lib (where linuxdeploy
# puts libraries), one in the multiarch library folders first. Folders in
# the lists own no files. Output: ok <file> <package>, none <file>,
# diverted <file> <path>, or several <file> <packages>.
awk -F'\t' -v multiarch="$multiarch" '
  function tail(a, b,    x, y, i, j, n) {
    i = split(a, x, "/"); j = split(b, y, "/"); n = 0
    while (i > 0 && j > 0 && x[i] == y[j]) { n++; i--; j-- }
    return n
  }
  FILENAME == ARGV[1] { n = $0; sub(/.*\//, "", n); want[n] = want[n] SUBSEP $0; files[++nf] = $0; next }
  FILENAME == ARGV[2] { diverted[$0] = 1; next }
  {
    d = $0; sub(/\/[^\/]*$/, "", d); folder[d] = 1
    n = $0; sub(/.*\//, "", n)
    if (!(n in want)) next
    pkg = FILENAME; sub(/.*\//, "", pkg); sub(/\.list$/, "", pkg)
    cands[n] = cands[n] SUBSEP pkg "\t" $0
  }
  END {
    libdir = "^/(usr/)?lib/" multiarch "/[^/]+$"
    for (k = 1; k <= nf; k++) {
      f = files[k]; n = f; sub(/.*\//, "", n)
      m = split(cands[n], c, SUBSEP); best = 0; split("", seen); div = ""
      for (i = 2; i <= m; i++) {
        split(c[i], pc, "\t")
        if (pc[2] in folder) continue
        if (pc[2] in diverted) { div = pc[2]; continue }
        s = tail(f, substr(pc[2], 2))
        if (f ~ /^usr\/lib\/[^\/]+$/ && pc[2] ~ libdir) s += 0.5
        if (s > best) { best = s; split("", seen) }
        if (s == best) { u = pc[1]; sub(/:.*/, "", u); if (!(u in seen) || pc[1] < seen[u]) seen[u] = pc[1] }
      }
      count = 0; names = ""
      for (u in seen) { count++; names = names " " seen[u] }
      if (count == 1) print "ok\t" f "\t" substr(names, 2)
      else if (count > 1) print "several\t" f "\t" substr(names, 2)
      else if (div != "") print "diverted\t" f "\t" div
      else print "none\t" f
    }
  }' "$work/files" "$work/diverted" "$admindir"/info/*.list >"$work/owners"

bad=0
declare -A pkgs=()
while IFS=$'\t' read -r state f pkg; do
  case $state in
    ok) pkgs[${pkg%%:*}]=$pkg ;;
    several)
      echo "::error::$name: $f matches files of several packages ($pkg) equally well. See which one linuxdeploy copied (the build log, dpkg -S) and remove the other from the runner before the build (apt-get remove), or make scripts/appimage-sources.sh prefer it"
      bad=1 ;;
    diverted) echo "::error::$name: $f matches $pkg, which is diverted (dpkg-divert --list)"; bad=1 ;;
    none)
      # A library link ldconfig made is in no package; the file it points
      # to is. Only the two library folders linuxdeploy copies them from.
      owner=""
      for dir in "/usr/lib/$multiarch" "/lib/$multiarch"; do
        [ -L "$dir/${f##*/}" ] || continue
        real=$(readlink -f "$dir/${f##*/}")
        # dpkg may record the same file under /lib or /usr/lib (merged /usr).
        owner=$(grep -lFx -e "$real" -e "${real#/usr}" "$admindir"/info/*.list | sed 's|.*/||; s|\.list$||' | head -1 || true)
        if [ -n "$owner" ]; then break; fi
      done
      if [ -n "$owner" ]; then pkgs[${owner%%:*}]=$owner
      else echo "::error::$name: no Ubuntu package owns $f"; bad=1
      fi ;;
  esac
done <"$work/owners"

if [ "${#pkgs[@]}" -eq 0 ]; then
  echo "::error::$name: no files from Ubuntu packages found"
  exit 1
fi

# The runtime at the front of the file.
if ! runtime=$("$appimage" --appimage-version 2>&1); then
  echo "::error::$name: \`--appimage-version\` failed: $runtime"; bad=1
fi
runtime=$(sed -n 's/^AppImage runtime version: //p' <<<"$runtime")
if ! offset=$("$appimage" --appimage-offset 2>&1) || ! [[ $offset =~ ^[0-9]+$ ]]; then
  echo "::error::$name: \`--appimage-offset\` failed: $offset"; bad=1; offset=0
fi
if [ "$runtime" != "$expected_runtime" ]; then
  echo "::error::$name: the AppImage runtime is ${runtime:-unknown}, scripts/notices/appimage.txt and the runtime licences beside it describe $expected_runtime. Check what the new build links (its src/runtime/Makefile, scripts/ and Alpine versions), update scripts/notices/appimage* and the runtime licence files, then expected_runtime in scripts/appimage-sources.sh"
  bad=1
fi

# Every /usr/share/common-licenses/<name> the copyright files refer to must be
# among the texts THIRD-PARTY-NOTICES.txt carries (with base-files' links:
# GPL, LGPL, GFDL; GPL-2.0 and GPL-3.0 mean GPL-2 and GPL-3).
texts="$(cd "$(dirname "$0")" && pwd)/notices/common-licenses"
while read -r ref; do
  case $ref in
    GPL | GPL-3.0) file=GPL-3 ;;
    LGPL) file=LGPL-3 ;;
    GFDL) file=GFDL-1.3 ;;
    GPL-2.0) file=GPL-2 ;;
    *) file=$ref ;;
  esac
  if [ ! -f "$texts/$file" ]; then
    echo "::error::$name: copyright files refer to /usr/share/common-licenses/$ref, which scripts/notices/common-licenses/ lacks; add it from Ubuntu 22.04's base-files"
    bad=1
  fi
done < <(grep -ohE '/usr/share/common-licenses/[A-Za-z0-9.+-]*[A-Za-z0-9]' "$root"/usr/share/doc/*/copyright | sed 's|.*/||' | LC_ALL=C sort -u)

runtime_sha=unknown
[ "$offset" -gt 0 ] && runtime_sha=$(head -c "$offset" "$appimage" | sha256sum | cut -d' ' -f1)
apprun_sha=$(sha256sum "$root/AppRun.wrapped" | cut -d' ' -f1)

{
  echo "# What $name carries that mcpwarp's build didn't make. See THIRD-PARTY-NOTICES.txt."
  echo "#"
  echo "# AppImage runtime (the first $offset bytes, sha256 $runtime_sha): $runtime"
  echo "# AppRun.wrapped (sha256 $apprun_sha): AppImageKit's AppRun, https://github.com/tauri-apps/binary-releases/releases/tag/apprun-old"
  echo "#"
  echo "# Ubuntu 22.04 packages it takes files from. Licences: usr/share/doc/<package>/copyright"
  echo "# inside the AppImage where present, and debian/copyright in every source package."
  echo "# binary-package version source-package source-version source"
} >"$out"

# Ubuntu archive hosts (and their mirrors), as apt-cache policy names them.
ubuntu='^https?://([a-z0-9-]+\.)*(archive|ports|security)\.ubuntu\.com/'
declare -A published=()
listed=0
for p in $(printf '%s\n' "${!pkgs[@]}" | LC_ALL=C sort); do
  q=${pkgs[$p]}
  read -r pkg version src srcversion \
    < <(dpkg-query --admindir="$admindir" -W -f='${Package} ${Version} ${source:Package} ${source:Version}\n' "$q") || true
  if [ -z "${srcversion:-}" ]; then
    echo "::error::$name: dpkg-query has no version or source package for $q"; bad=1; continue
  fi
  # The installed version's origins; a superseded one may only show dpkg's status file.
  origins=$(apt-cache policy "$q" | awk '/^ \*\*\* /{on=1; next} /^     [^ ]/{on=0} on && $2 ~ /^[a-z]+:\/\//{print $2}')
  foreign=$(grep -vE "$ubuntu" <<<"$origins" | grep . | tr '\n' ' ' || true)
  if [ -n "$foreign" ]; then
    echo "::error::$name: $q $version comes from ${foreign% }, not the Ubuntu archive"; bad=1; continue
  fi
  # The link must exist: the source version is published in Ubuntu's primary
  # archive (asked once per source version).
  if [ -z "${published[$src $srcversion]:-}" ]; then
    published[$src $srcversion]=$(curl -fsS --connect-timeout 10 --max-time 30 --retry 3 \
      --get "https://api.launchpad.net/1.0/ubuntu/+archive/primary" \
      --data-urlencode ws.op=getPublishedSources --data-urlencode "source_name=$src" \
      --data-urlencode "version=$srcversion" --data-urlencode exact_match=true | jq -er .total_size) \
      || published[$src $srcversion]=no-answer
  fi
  case ${published[$src $srcversion]} in
    no-answer)
      echo "::error::$name: Launchpad didn't answer for $src $srcversion (source of $pkg); re-run the job"; bad=1; continue ;;
    0)
      echo "::error::$name: $src $srcversion (source of $pkg) is not published in Ubuntu's primary archive; $pkg likely comes from a PPA or a local build. Remove it from the runner, or install the Ubuntu one"
      bad=1; continue ;;
  esac
  echo "$pkg $version $src $srcversion https://launchpad.net/ubuntu/+source/$src/$srcversion" >>"$out"
  listed=$((listed + 1))
  [ -f "$root/usr/share/doc/$pkg/copyright" ] \
    || echo "::warning::$name: no usr/share/doc/$pkg/copyright inside; its source has debian/copyright"
done
echo "$name: $listed packages listed in ${out##*/}"
exit "$bad"
