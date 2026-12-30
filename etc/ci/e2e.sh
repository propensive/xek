#!/usr/bin/env bash
#
# The end-to-end check: package the example application around a real client stub, run the
# result, and require it to behave as a command should.
#
# This is the only stage that exercises the whole chain at once — a stub built (or fetched)
# from this repository, an `ETHRCFG` record and an application JAR joined to it by the `xek`
# command (itself an XEK executable, so the chain is exercised twice), a daemon started over the
# launcher protocol, and its output carried back. It is
# also the only stage that needs a daemon implementation, which is why it lives here and not in
# the test suite.
#
# Beyond the greeting, the cases exercise what the launcher does *around* an invocation — the
# things a daemon cannot do for itself and a unit test cannot see: end-of-file on a piped stdin,
# argument values reaching the application intact, exit statuses, and signals in each of their
# delivery paths. Each case is one shell interaction, of the kind a user would have.
#
# Usage: ./etc/ci/e2e.sh          (or `make e2e`)
#
# Requires dist/client to be populated — `make client-build`, or `make client-fetch
# RUNNERS_VERSION=X` where the Rust toolchain is unavailable.

set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

if [[ ! -d dist/client ]]; then
  echo "e2e: dist/client not found — run \`make client-build\` or \`make client-fetch RUNNERS_VERSION=X\`" >&2
  exit 1
fi

case "$(uname -s)-$(uname -m)" in
  Darwin-arm64)  LABEL=macos-arm64 ;;
  Darwin-x86_64) LABEL=macos-x64 ;;
  Linux-aarch64) LABEL=linux-arm64 ;;
  Linux-x86_64)  LABEL=linux-x64 ;;
  *) echo "e2e: unsupported host $(uname -s)-$(uname -m)" >&2; exit 1 ;;
esac

if [[ ! -f "dist/client/client-$LABEL" ]]; then
  echo "e2e: dist/client/client-$LABEL not found (host platform $LABEL)" >&2
  exit 1
fi

echo "e2e: assembling the example application for $LABEL"
./mill xek.example.assembly

JAR=out/xek/example/assembly.dest/out.jar
OUT=dist/hello
mkdir -p dist
rm -f "$OUT"

# `xek`, the command a shell user runs. Under E2E_DAEMON=legacy, dist/xek is itself wrapped in the
# local stub, which the pinned daemon cannot serve (that is what this mode checks below), so `xek`
# runs with no launcher at all.
xek() {
  if [[ "${E2E_DAEMON:-}" == "legacy" ]]; then ./mill xek.cli.bootstrap "$@"
  else ./dist/xek "$@"
  fi
}

# Package with `xek`, from the local stubs: a native executable for one platform, with no
# download and no hash check. `package <output> [option…]`.
package() {
  local output=$1; shift
  xek build --platform "$LABEL" --client "$PWD/dist/client" "$@" "$PWD/$JAR" "$output"
}

if [[ "${E2E_DAEMON:-}" != "legacy" && ! -x dist/xek ]]; then
  echo "e2e: dist/xek not found — run \`make xek\`" >&2; exit 1
fi
package "$PWD/$OUT"

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

failures=0

fail() {
  echo "e2e: FAIL — $1" >&2
  failures=$((failures + 1))
}

pass() {
  echo "e2e: ok — $1"
}

# Runs a command under a deadline, so a regression that hangs — an invocation that never sees
# the end of its input, say — fails rather than blocking the build. `exec` replaces perl with
# the command, so the alarm kills the command itself; a shell's `wait` reports 142 for it.
limit() {
  perl -e 'alarm shift @ARGV; exec @ARGV or exit 127' "$@"
}

# `command` in the background, with stdout captured. A backgrounded command has no terminal
# on stdin, so this is the piped-stdin delivery path for signals: SIGINT arrives as a `Signal`
# document, never as a byte. A shell without job control starts a background command with
# INT and QUIT *ignored*, which the launcher honours (see the HUP case below), so perl puts
# the default dispositions back before the exec.
started() {
  perl -e '$SIG{INT} = "DEFAULT"; $SIG{QUIT} = "DEFAULT"; exec @ARGV or exit 127' "$@" \
    > "$TMP/out" 2> "$TMP/err" &
  BG=$!
  # The trap the cases send their signals to exists once the invocation does; allow a warm
  # daemon a moment.
  sleep 1
}

# As `started`, but with no daemon running and no pause: whatever is sent next arrives during
# the cold start, before there is a session to carry it.
started_cold() {
  pkill -f 'ethereal.name=hello ' >/dev/null 2>&1 || true
  while pgrep -f 'ethereal.name=hello ' >/dev/null 2>&1; do sleep 0.1; done
  perl -e '$SIG{INT} = "DEFAULT"; $SIG{QUIT} = "DEFAULT"; exec @ARGV or exit 127' "$@" \
    > "$TMP/out" 2> "$TMP/err" &
  BG=$!
  sleep 0.3
}

expect() {  # expect <description> <expected> <actual>
  if [[ "$3" == "$2" ]]; then pass "$1"; else fail "$1: expected '$2', got '$3'"; fi
}

expect_status() {  # expect_status <description> <expected> <actual>
  if [[ "$3" == "$2" ]]; then pass "$1"; else fail "$1: expected status $2, got $3"; fi
}

echo "e2e: running $OUT"

# Self-upgrade (spec/ethrcfg.md, spec/layout.md). A launcher handles a staged `.pending` before
# it contacts any daemon, so these cases need none: each stages a candidate beside a keyed v1,
# runs v1 once, and reads what the launcher did from the executable's bytes and from
# `.upgrade-result`. They run under their own name and data directory, so as not to disturb the
# cases below. The releases are signed by `xek` and verified by the stub: the two implementations of
# the statement meet here.
echo "e2e: checking self-upgrade"

UP="$TMP/up"
mkdir -p "$UP/bin" "$UP/data/hello-up"
xek keygen --out "$UP/release" 2>/dev/null
xek keygen --out "$UP/recovery" 2>/dev/null
keyed=(--public-key "$UP/release.pub" --recovery-key "$UP/recovery.pub")
package "$UP/v1" --build-id 1 "${keyed[@]}" --app-id propensive/hello
package "$UP/v2" --build-id 2 "${keyed[@]}" --app-id propensive/hello
package "$UP/other" --build-id 2 "${keyed[@]}" --app-id propensive/other
xek sign --key "$UP/release.seed" --in "$UP/v2" --out "$UP/v2.signed" 2>/dev/null
xek sign --key "$UP/recovery.seed" --in "$UP/v2" --out "$UP/v2.recovered" 2>/dev/null
xek sign --key "$UP/release.seed" --in "$UP/other" --out "$UP/other.signed" 2>/dev/null
# One byte of the stub changed after signing.
cp "$UP/v2.signed" "$UP/v2.tampered"
printf '\x00' | dd of="$UP/v2.tampered" bs=1 seek=4096 conv=notrunc 2>/dev/null

upgrade() {  # upgrade <description> <candidate> <expected outcome> <expected executable>
  # A new file, not v1 copied over the last one: macOS kills an executable rewritten in place.
  rm -f "$UP/bin/hello-up" "$UP/data/hello-up/.upgrade-result"
  cp "$UP/v1" "$UP/bin/hello-up"
  cp "$2" "$UP/data/hello-up/.pending"
  XDG_DATA_HOME="$UP/data" limit 60 "$UP/bin/hello-up" > /dev/null 2>&1 || true
  pkill -f 'ethereal.name=hello-up' >/dev/null 2>&1 || true
  local result
  result=$(cut -d' ' -f1-3 "$UP/data/hello-up/.upgrade-result" 2>/dev/null) || true
  expect "$1 is reported" "$3" "$result"
  if cmp -s "$UP/bin/hello-up" "$4"; then pass "$1 leaves the right executable"
  else fail "$1 leaves the wrong executable"; fi
  if [[ -e "$UP/data/hello-up/.pending" ]]; then fail "$1 leaves .pending behind"; fi
}

upgrade "a signed upgrade" "$UP/v2.signed" "applied 2 1" "$UP/v2.signed"
if cmp -s "$UP/bin/.hello-up.old" "$UP/v1"; then pass "the replaced executable is kept beside it"
else fail "the replaced executable is not at .hello-up.old"; fi
upgrade "a tampered upgrade" "$UP/v2.tampered" "bad-signature 2 1" "$UP/v1"
upgrade "an upgrade for another application" "$UP/other.signed" "wrong-application 2 1" "$UP/v1"
upgrade "an upgrade signed with the recovery key" "$UP/v2.recovered" "applied 2 1" "$UP/v2.recovered"
rm -rf "${XDG_STATE_HOME:-$HOME/.local/state}/hello-up" "${XDG_RUNTIME_DIR:-/nonexistent}/hello-up"

# A daemon that predates this client's protocol base cannot serve it, and must say so rather
# than hang or loop: the launcher connects, the daemon closes on `init`, and the launcher
# reports the mismatch with status 2. That is the whole check while the pinned Soundness
# release is such a daemon (see the Makefile); the cases below wait for the release that
# speaks this base.
if [[ "${E2E_DAEMON:-}" == "legacy" ]]; then
  status=0; actual=$(limit 60 "$OUT" 2>&1) || status=$?
  expect_status "a daemon of another base is refused" 2 "$status"
  if [[ "$actual" == *"speaks another launcher protocol"* ]]; then
    pass "the mismatch is reported"
  else
    fail "the mismatch is not reported: '$actual'"
  fi
  pkill -f 'ethereal.name=hello' >/dev/null 2>&1 || true
  if [[ "$failures" -ne 0 ]]; then echo "e2e: $failures failure(s)" >&2; exit 1; fi
  echo "e2e: legacy daemon refused as expected; the session cases are skipped"
  exit 0
fi

# The greeting: the whole chain works at all.
expect "prints the greeting" "Hello world" "$("$OUT")"

# A piped stdin reaches end-of-file (#1): without the half-close, `cat` never returns.
actual=$(printf 'one\ntwo\n' | limit 20 "$OUT" cat) || true
expect "a piped stdin reaches EOF" "$(printf 'one\ntwo')" "$actual"

# An empty stdin does too.
actual=$(limit 20 "$OUT" cat < /dev/null) || true
expect "an empty stdin reaches EOF" "" "$actual"

# The launcher reserves no argument: its old `--download`, once taken as the sole argument,
# reaches the application like any other (#6).
expect "--download reaches the application" "--download" "$("$OUT" args --download)"

# The wrapper mode is selected by an environment variable, so its old sentinel is an
# ordinary argument (#6).
expect "{wrap-java} reaches the application" "{wrap-java}" "$("$OUT" args '{wrap-java}')"

# An argument that is not UTF-8 no longer aborts the launcher (#4): it arrives with U+FFFD
# in place of the byte, as the JVM itself would decode it.
actual=$("$OUT" args $'ok\xff' && echo "/$?") || echo "/$?"
expect "a non-UTF-8 argument does not abort the launcher" "$(printf 'ok\xef\xbf\xbd')/0" "$actual"

# A path naming one of the client's descriptors is readable in the daemon (#10): process
# substitution, /dev/stdin on a pipe, and /dev/stdin on a regular file (resolved to its path).
actual=$(limit 20 "$OUT" read <(printf 'substituted')) || true
expect "process substitution is readable" "substituted" "$actual"
actual=$(printf 'piped' | limit 20 "$OUT" read /dev/stdin) || true
expect "/dev/stdin on a pipe is readable" "piped" "$actual"
printf 'from a file' > "$TMP/in"
actual=$(limit 20 "$OUT" read /dev/stdin < "$TMP/in") || true
expect "/dev/stdin on a file is readable" "from a file" "$actual"

# …and a literal argument that merely looks like one is text, never rewritten (#10).
expect "a literal /dev/fd/38 is an ordinary argument" "/dev/fd/38" "$("$OUT" args /dev/fd/38)"
expect "a literal /dev/stdin is an ordinary argument" "/dev/stdin" "$("$OUT" args /dev/stdin)"

# A large piped stdin round-trips intact: more than a window of credit in each direction.
head -c 1000000 /dev/urandom > "$TMP/big"
limit 60 "$OUT" cat < "$TMP/big" > "$TMP/big.out" || true
if cmp -s "$TMP/big" "$TMP/big.out"; then pass "a megabyte of stdin round-trips"; else fail "a megabyte of stdin did not round-trip"; fi

# A reader that goes away ends the invocation (stdout is `closed`) rather than hanging it.
actual=$(limit 20 "$OUT" cat < "$TMP/big" | head -c 5 | wc -c | tr -d ' ') || true
expect "a closed stdout ends the invocation" "5" "$actual"

# Exit statuses and stderr are carried back.
status=0; "$OUT" exit 3 || status=$?
expect_status "the exit status is carried back" 3 "$status"
expect "stderr is carried back" "oops" "$("$OUT" stderr oops 2>&1 >/dev/null)"

# A forwarded signal reaches the application as a `Signal` document.
started "$OUT" signal; kill -USR1 "$BG"; wait "$BG" || true
expect "USR1 is forwarded" "USR1" "$(cat "$TMP/out")"

# QUIT is in the forwarded set (#12).
started "$OUT" signal; kill -QUIT "$BG"; wait "$BG" || true
expect "QUIT is forwarded" "QUIT" "$(cat "$TMP/out")"

# A stop and a continue are survived, and both are reported to the application (#12).
started "$OUT" signal; kill -TSTP "$BG"; sleep 0.5; kill -CONT "$BG" 2>/dev/null || true
status=0; wait "$BG" || status=$?
expect "TSTP is forwarded before stopping" "TSTP" "$(cat "$TMP/out")"
expect_status "a stopped and continued invocation completes" 0 "$status"

# An accepted TERM ends the launcher by that signal, once stderr has drained (#5): the
# shell reports 143, not 1.
started "$OUT" sleep 30; kill -TERM "$BG"; status=0; wait "$BG" || status=$?
expect_status "an accepted TERM reports 128+15" 143 "$status"

# A rejected signal — `sleep` traps only TERM — takes its default action.
started "$OUT" sleep 30; kill -INT "$BG"; status=0; wait "$BG" || status=$?
expect_status "a rejected INT reports 128+2" 130 "$status"

# A signal inherited ignored stays ignored (#3): under `trap '' HUP` the launcher installs no
# handler, the daemon is never told, and the launcher survives to print the timeout.
( trap '' HUP; exec "$OUT" signal > "$TMP/out" 2> "$TMP/err" ) &
BG=$!; sleep 1; kill -HUP "$BG"; status=0; wait "$BG" || status=$?
expect "an ignored HUP is not forwarded" "(timeout)" "$(cat "$TMP/out")"
expect_status "an ignored HUP does not kill the launcher" 0 "$status"

# A signal which arrives while the daemon is still starting is held, and reaches the
# application's trap once the invocation exists (#112); before, the launcher died of it.
started_cold "$OUT" signal; kill -INT "$BG"; status=0; wait "$BG" || status=$?
expect "an INT during a cold start is forwarded" "INT" "$(cat "$TMP/out")"
expect_status "an INT during a cold start does not kill the launcher" 0 "$status"

# The same signal a second time, still with no session, is not held: a daemon which never
# starts must not make the launcher uninterruptible. The daemon it leaves starting is the one
# the next case waits for.
started_cold "$OUT" signal; kill -INT "$BG"; sleep 0.1; kill -INT "$BG"; status=0; wait "$BG" || status=$?
expect_status "a second INT during a cold start reports 128+2" 130 "$status"

# A background job under job control completes instead of stopping on SIGTTOU (#2). With
# stdin on a terminal the job is in a background process group; elsewhere the case is the
# same invocation without the hazard, and passes trivially.
set -m
"$OUT" > "$TMP/out" 2> "$TMP/err" &
BG=$!
set +m
for _ in $(seq 1 40); do
  [[ "$(cat "$TMP/out" 2>/dev/null)" == "Hello world" ]] && break
  sleep 0.25
done
if [[ "$(cat "$TMP/out")" == "Hello world" ]]; then
  pass "a background job completes"
else
  fail "a background job did not complete: $(jobs -l 2>/dev/null | tr '\n' ' ')"
  kill -KILL "$BG" 2>/dev/null || true
fi
wait "$BG" 2>/dev/null || true

# `--shrink`: the same application, built from only what its main class reaches, is smaller and
# still a daemon which answers. It runs under its own name, so as to have its own daemon.
echo "e2e: checking a shrunk executable"

SHRUNK="$TMP/helloshrunk"
package "$SHRUNK" --shrink
expect "a shrunk executable prints the greeting" "Hello world" "$(limit 120 "$SHRUNK")"
expect "a shrunk executable is passed its arguments" "one" "$(limit 20 "$SHRUNK" args one)"
pkill -f 'ethereal.name=helloshrunk' >/dev/null 2>&1 || true
rm -rf "${XDG_STATE_HOME:-$HOME/.local/state}/helloshrunk" "${XDG_RUNTIME_DIR:-/nonexistent}/helloshrunk"

if [[ "$(wc -c < "$SHRUNK")" -lt "$(wc -c < "$OUT")" ]]; then pass "a shrunk executable is smaller"
else fail "a shrunk executable is no smaller: $(wc -c < "$SHRUNK") bytes, against $(wc -c < "$OUT")"
fi

# On a terminal the launcher owns, an interrupted invocation leaves the terminal as it found it
# (spec/launcher.md, *Who has the interrupt key*): the launcher dies of the signal, and nothing
# runs afterwards to put the attributes back, so it does so first. `script` gives the launcher
# a terminal of its own to be in the foreground of; the shell inside records the terminal's
# attributes on either side of the invocation. As in `started`, perl puts back the default
# dispositions a background command is started without.
echo "e2e: checking an interrupt on a terminal"

cat > "$TMP/on-terminal" <<SCRIPT
stty -g > "$TMP/tty-before"
perl -e '\$SIG{INT} = "DEFAULT"; \$SIG{QUIT} = "DEFAULT"; exec @ARGV or exit 127' "$PWD/$OUT" sleep 30
echo \$? > "$TMP/tty-status"
stty -g > "$TMP/tty-after"
SCRIPT
rm -f "$TMP/tty-before" "$TMP/tty-status" "$TMP/tty-after"
case "$(uname -s)" in
  Darwin) sleep 60 | limit 60 script -q /dev/null bash "$TMP/on-terminal" > /dev/null 2>&1 & ;;
  *)      sleep 60 | limit 60 script -qec "bash $TMP/on-terminal" /dev/null > /dev/null 2>&1 & ;;
esac
BG=$!
launcher=
for _ in $(seq 1 40); do
  launcher=$(pgrep -n -f "$PWD/$OUT sleep 30") || true
  [[ -n "$launcher" ]] && break
  sleep 0.25
done
if [[ -z "$launcher" ]]; then
  fail "the launcher did not start on a terminal"
else
  sleep 1
  kill -INT "$launcher"
  for _ in $(seq 1 40); do [[ -s "$TMP/tty-after" ]] && break; sleep 0.25; done
  expect_status "a rejected INT on a terminal reports 128+2" 130 "$(cat "$TMP/tty-status" 2>/dev/null)"
  if [[ -s "$TMP/tty-before" && "$(cat "$TMP/tty-before")" == "$(cat "$TMP/tty-after" 2>/dev/null)" ]]; then
    pass "an interrupted launcher leaves the terminal as it found it"
  else
    fail "an interrupted launcher left the terminal changed: $(cat "$TMP/tty-after" 2>/dev/null)"
  fi
fi
kill "$BG" 2>/dev/null || true
wait "$BG" 2>/dev/null || true

# A completion request is on a deadline (spec/launcher.md, *Completion requests*): the shell,
# and the user with it, waits for the command to return. Given a deadline no JVM can start
# within, a request to a cold daemon returns nothing, promptly and silently; the daemon it
# started carries on, and the invocation which follows waits for that daemon and is served by
# it. Under its own name, so as to have a daemon that is not yet running.
echo "e2e: checking the deadline on a completion request"

TAB="$TMP/hellotab"
cp "$OUT" "$TAB"
status=0
XEK_COMPLETION_TIMEOUT_MS=50 limit 20 "$TAB" '{completions}' bash 1 0 none -- hellotab '' \
  > "$TMP/out" 2> "$TMP/err" || status=$?
expect_status "a completion request past its deadline exits 124" 124 "$status"
expect "a completion request past its deadline offers nothing" "" "$(cat "$TMP/out")"
expect "a completion request past its deadline says nothing" "" "$(cat "$TMP/err")"
expect "the daemon it started serves the next invocation" "Hello world" "$(limit 60 "$TAB")"
status=0
limit 20 "$TAB" '{completions}' bash 1 0 none -- hellotab '' > /dev/null 2>&1 || status=$?
expect_status "a completion request within its deadline succeeds" 0 "$status"
pkill -f 'ethereal.name=hellotab' >/dev/null 2>&1 || true
rm -rf "${XDG_STATE_HOME:-$HOME/.local/state}/hellotab" "${XDG_RUNTIME_DIR:-/nonexistent}/hellotab"

if [[ "$failures" -ne 0 ]]; then
  echo "e2e: $failures failure(s)" >&2
  exit 1
fi

# A launcher must run its OWN bytes whatever the working directory holds. The shell leaves a
# bare name in argv[0] after a $PATH lookup, and resolving that name against the working
# directory picks up any same-named neighbour instead — which the JVM then rejects as an
# invalid JAR. See `resolve_script` in src/client/src/main.rs.
echo "e2e: checking a \$PATH invocation shadowed by a same-named directory"

SHADOW=$(mktemp -d)
trap 'rm -rf "$SHADOW"' EXIT

# A distinct name, so this stage gets its own daemon and state directory rather than
# disturbing the one the check above just started.
mkdir -p "$SHADOW/bin" "$SHADOW/cwd/hellopath"
cp "$OUT" "$SHADOW/bin/hellopath"

SHADOWED=$(cd "$SHADOW/cwd" && PATH="$SHADOW/bin:$PATH" hellopath)

pkill -f 'ethereal.name=hellopath' >/dev/null 2>&1 || true
rm -rf "${XDG_STATE_HOME:-$HOME/.local/state}/hellopath" "${XDG_RUNTIME_DIR:-/nonexistent}/hellopath"

if [[ "$SHADOWED" != "Hello world" ]]; then
  echo "e2e: shadowed by \$PWD/hellopath — expected 'Hello world', got '$SHADOWED'" >&2
  exit 1
fi

echo "e2e: ok — a shadowed \$PATH invocation printed '$SHADOWED'"

echo "e2e: all cases passed"
