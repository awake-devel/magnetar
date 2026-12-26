#!/bin/sh
# Tests of scripts/release.sh in a scratch copy, with stub git, gh and build-android.sh.
# Nothing is built, tagged, pushed or published, and no key is made or read.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d "${TMPDIR:-${XDG_CACHE_HOME:-$HOME/.cache}}/magnetar-release-test.XXXXXX")
trap 'rm -rf "$work"' EXIT
repo=$work/repo
mkdir -p "$work/bin" "$repo/scripts" "$repo/docs/release-notes" "$repo/android"
cp "$here/release.sh" "$repo/scripts/release.sh"
printf '[workspace.package]\nversion = "9.9.9"\n' >"$repo/Cargo.toml"
echo 'services: {}' >"$repo/compose.yml"
cat >"$repo/scripts/build-android.sh" <<'STUB'
echo build-android >>"$STUB_LOG"
STUB
cat >"$work/bin/git" <<'STUB'
#!/bin/sh
case "$1" in
  rev-parse) echo 0123456789abcdef ;;
  status | describe | ls-remote) ;;
  log) echo '- a commit' ;;
  *) echo "unexpected: git $*" >&2; exit 9 ;;
esac
STUB
cat >"$work/bin/gh" <<'STUB'
#!/bin/sh
echo "gh $1 $2" >>"$STUB_LOG"
case "$1 $2" in
  'release view') printf '%s\n' magnetar-server-x86_64-linux magnetar-server-aarch64-linux SHA256SUMS ;;
  'release download') while [ "$1" != --output ]; do shift; done; : >"$2" ;;
  'release upload' | 'release edit') ;;
  *) exit 9 ;;
esac
STUB
chmod +x "$work/bin/"*

failed=0
fail() { echo "FAILED: $1" >&2; failed=1; }
# run <args>: release.sh with the stubs; its status in $status, its calls in $work/log.
run() {
  : >"$work/log"
  status=0
  env PATH="$work/bin:$PATH" STUB_LOG="$work/log" bash "$repo/scripts/release.sh" "$@" \
    >"$work/out" 2>&1 || status=$?
}
# refused <what> <text of the message>: it failed, before any build and any change on GitHub.
refused() {
  [ "$status" != 0 ] || fail "$1: not refused"
  grep -q -- "$2" "$work/out" || fail "$1: the message does not say \"$2\""
  ! grep -Eq 'build-android|release (upload|edit)' "$work/log" || fail "$1: it went on: $(cat "$work/log")"
}

# No notes file.
run --publish --no-apk
refused 'publish without notes' 'docs/release-notes/v9.9.9.md'
run --publish --no-apk --suffix rc1
refused 'publish of a pre-release without notes' 'docs/release-notes/v9.9.9-rc1.md'

# Notes given, or in their place.
echo notes >"$work/notes.md"
run --publish --no-apk --notes "$work/notes.md"
[ "$status" = 0 ] || fail "publish with --notes: $(cat "$work/out")"
grep -q 'release edit' "$work/log" || fail 'publish with --notes: nothing published'
echo notes >"$repo/docs/release-notes/v9.9.9.md"
run --publish --no-apk
[ "$status" = 0 ] || fail "publish with a notes file: $(cat "$work/out")"

# No release key: a build would make a new one, and phones refuse an app signed with it.
for mode in --build --publish; do
  run $mode
  refused "$mode without a release key" 'android/keystore/keystore.properties'
done
run --build --no-apk
[ "$status" = 0 ] || fail "a build without the APK needs no key: $(cat "$work/out")"

[ "$failed" = 0 ] && echo "release.sh: all tests passed"
exit "$failed"
