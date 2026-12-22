#!/bin/sh
# pmq.sh - run commands on the host through pmq, using sh and a few standard
# tools (sed, awk, grep, tr, sleep, wc, cat, tail). Each command checks for
# the ones it needs and says which is missing.
#
# The pmq daemon writes this file into its folder. Call it from wherever that
# folder is visible (for example inside a sandbox):
#
#   sh .pmq/pmq.sh run [options] 'command'      run, wait, print output, exit with its code
#   sh .pmq/pmq.sh run [options] -f FILE [ARG…] the same for a script file: nothing to quote
#   sh .pmq/pmq.sh start [options] 'command'    start in the background, print its id
#   sh .pmq/pmq.sh wait [-w WAIT] ID            wait for ID, print output, exit with its code
#   sh .pmq/pmq.sh tail [-n LINES] ID           print the end of what ID has written so far
#   sh .pmq/pmq.sh output ID                    print everything ID has written so far
#   sh .pmq/pmq.sh cancel ID                    stop ID
#   sh .pmq/pmq.sh status                       is the daemon alive, what is running
#   sh .pmq/pmq.sh clean [force]                archive the queue and start fresh
#
# options:  -t TIMEOUT  time limit for the command, e.g. 90s, 10m
#           -d DIR      working directory on the host
#           -i ID       request id (lower-case letters, digits, . _ -)
#           -s SHELL    sh, bash, powershell, pwsh or cmd
#           -p PRESET   environment preset, e.g. quiet-npm; may be repeated
#           -w WAIT     stop waiting after this long, e.g. 170, 170s, 3m
#
# Exit code: the command's own; 123 still running when WAIT ran out (the
# command goes on: `wait ID` picks it up again); 124 time limit; 125
# cancelled, rejected or interrupted; 126 pmq itself failed (daemon not
# running, bad usage).
# Output over 64 KiB is cut to its start and end; `output ID` prints all of it.

die() { echo "pmq.sh: $*" >&2; exit 126; }

# need TOOL...: stop with a clear message unless every TOOL can be run here.
# Nothing but sh itself is taken for granted: a sandbox may lack any of them.
need() {
	for tool in "$@"; do
		command -v "$tool" >/dev/null 2>&1 ||
			die "'$tool' is not installed here and 'pmq.sh ${cmd:-help}' needs it; install it, or use the pmq-rs program instead, which needs no other tool"
	done
}

cmd=${1:-}
case $0 in
*/*) dir=${0%/*} ;;
*) dir=. ;;
esac
dir=$(CDPATH= cd -- "$dir" && pwd) || die "cannot find the folder this script is in"
[ -d "$dir" ] || die "cannot find the folder this script is in"
need printf
tab=$(printf '\t')
cr=$(printf '\r')

# esc STRING: STRING as the inside of a JSON string.
esc() {
	printf '%s' "$1" |
		sed -e 's/\\/\\\\/g' -e 's/"/\\"/g' -e "s/$tab/\\\\t/g" -e "s/$cr/\\\\r/g" |
		awk 'BEGIN { ORS = "" } NR > 1 { print "\\n" } { print }'
}

heartbeat() { grep '"heartbeat"' "$dir/status.json" 2>/dev/null; }

alive() {
	grep -q '"state": "running"' "$dir/status.json" 2>/dev/null ||
		die "the pmq daemon is not running; ask the user to start it on the host"
}

# epoch: the time in seconds. `date +%s` is not in POSIX, so what it prints
# is checked, and awk is asked instead if that is not a number.
epoch() {
	now=$(date +%s 2>/dev/null)
	case $now in
	'' | *[!0-9]*) now=$(awk 'BEGIN { srand(); print srand() }' 2>/dev/null) ;;
	esac
	case $now in
	'' | *[!0-9]*) die "cannot tell the time here: neither 'date +%s' nor awk gives it" ;;
	esac
	echo "$now"
}

newid() {
	stamp=$(epoch) || exit 126
	echo "sh-$stamp-$$"
}

# plainid ID: ID as a file name. Upper case is folded, with a word about it.
plainid() {
	lower=$(printf '%s' "$1" | tr 'ABCDEFGHIJKLMNOPQRSTUVWXYZ' 'abcdefghijklmnopqrstuvwxyz')
	[ "$lower" = "$1" ] || echo "pmq.sh: using id '$lower': ids are lower-case" >&2
	case $lower in
	'' | *[!a-z0-9._-]* | [._-]*) die "id '$1' must be letters, digits, '.', '_' or '-', starting with a letter or digit" ;;
	esac
	printf '%s' "$lower"
}

# seconds TEXT: 170, 170s or 3m as a number of seconds.
seconds() {
	case $1 in
	*m) n=${1%m} scale=60 ;;
	*s) n=${1%s} scale=1 ;;
	*) n=$1 scale=1 ;;
	esac
	case $n in
	'' | *[!0-9]*) die "bad wait '$1': want seconds, such as 170, 170s or 3m" ;;
	esac
	echo $((n * scale))
}

# submit JSON-LINE: one write of one line.
submit() { printf '%s\n' "$1" >>"$dir/inbox.jsonl" || die "cannot write the inbox"; }

# field NAME FILE: a number or a simple string field of a result file.
field() { sed -n "1s/.*\"$1\":\"\\{0,1\\}\\([a-z0-9-]*\\).*/\\1/p" "$2"; }

# message FILE: the "output" text of a result file, unescaped. For pmq's own
# short messages; command output is read from the .log file instead.
message() {
	awk '{
		i = index($0, "\"output\":\"")
		if (!i) exit
		s = substr($0, i + 10)
		out = ""
		while (length(s)) {
			c = substr(s, 1, 1)
			if (c == "\"") break
			if (c == "\\") {
				c = substr(s, 2, 1)
				if (c == "n") c = "\n"
				else if (c == "t") c = "\t"
				else if (c == "r") c = "\r"
				s = substr(s, 2)
			}
			out = out c
			s = substr(s, 2)
		}
		printf "%s", out
	}' "$1"
}

nap() { sleep "$1" 2>/dev/null || sleep 1; }

# await ID [SECONDS]: block until ID has a result. Returns 1 if SECONDS ran
# out first. Gives up if the daemon dies.
await() {
	n=0
	beat=$(heartbeat)
	began=0
	[ -z "${2:-}" ] || began=$(epoch) || exit 126
	while [ ! -f "$dir/jobs/$1.json" ]; do
		# Look often at first, so a short command is noticed at once.
		if [ $n -lt 20 ]; then nap 0.05; else nap 0.2; fi
		n=$((n + 1))
		if [ -n "${2:-}" ] && [ $((n % 4)) -eq 0 ]; then
			now=$(epoch) || exit 126
			[ $((now - began)) -lt "$2" ] || return 1
		fi
		if [ $((n % 50)) -eq 0 ]; then
			now=$(heartbeat)
			[ "$now" != "$beat" ] || die "the pmq daemon stopped responding while '$1' was waiting"
			beat=$now
			alive
		fi
	done
}

# show ID: print the output of ID, bounded.
show() {
	log="$dir/jobs/$1.log"
	[ -f "$log" ] || return 0
	size=$(wc -c <"$log" | tr -d ' ')
	if [ "$size" -le 65536 ]; then
		cat "$log"
	else
		# `head -c` is not in POSIX: without it dd does the same, and
		# without either the whole output is printed.
		head -c 16384 "$log" 2>/dev/null || dd if="$log" bs=16384 count=1 2>/dev/null || {
			cat "$log"
			return 0
		}
		printf '\n[pmq: %s bytes dropped here; full output in jobs/%s.log]\n' $((size - 65536)) "$1"
		tail -c 49152 "$log"
	fi
}

# finish ID: print the output of a finished ID and exit like it did.
finish() {
	res="$dir/jobs/$1.json"
	status=$(field status "$res")
	code=$(field exit "$res")
	if [ -f "$dir/jobs/$1.log" ]; then
		show "$1"
	else
		# No command ran (bad options, cancelled early): show pmq's message.
		message "$res" >&2
	fi
	case $status in
	done) exit 0 ;;
	failed)
		[ "$code" -gt 0 ] 2>/dev/null && exit "$code"
		exit 126
		;;
	timeout)
		echo "pmq.sh: '$1' hit its time limit and was killed" >&2
		exit 124
		;;
	*)
		echo "pmq.sh: '$1' was $status" >&2
		exit 125
		;;
	esac
}

# waitfor ID [SECONDS]: wait, then finish; or say that it is still running.
waitfor() {
	if await "$1" "${2:-}"; then
		finish "$1"
	fi
	[ ! -f "$dir/jobs/$1.log" ] || tail -n 40 "$dir/jobs/$1.log"
	echo "pmq.sh: '$1' is still running after ${2}s; 'pmq.sh wait $1' waits for it again" >&2
	exit 123
}

[ $# -gt 0 ] && shift

# What each command runs besides sh, checked before anything is sent.
waiting="sleep awk wc tr cat tail"
case $cmd in
run) need sed awk grep tr $waiting ;;
start) need sed awk grep tr ;;
wait) need sed grep $waiting ;;
tail) need sed tail ;;
output) need cat ;;
cancel | clean) need sed awk grep sleep ;;
status) need grep cat ;;
esac

case $cmd in
run | start)
	id= timeout= cwd= shell= presets= wait= file=
	while [ $# -gt 1 ]; do
		case $1 in
		-t) timeout=$2 ;;
		-d) cwd=$2 ;;
		-i) id=$2 ;;
		-s) shell=$2 ;;
		-p) presets="$presets,\"$(esc "$2")\"" ;;
		-w) wait=$(seconds "$2") || exit 126 ;;
		-f) file=$2 ;;
		*) break ;;
		esac
		shift 2
	done
	usage="usage: pmq.sh $cmd [-t TIMEOUT] [-d DIR] [-i ID] [-s SHELL] [-p PRESET] [-w WAIT] 'command'  |  -f FILE [ARG…]"
	if [ -n "$file" ]; then
		[ -f "$file" ] || die "no such script file: $file"
		what="\"script\":\"$(esc "$(cat "$file")")\""
		args=
		for arg in "$@"; do args="$args,\"$(esc "$arg")\""; done
		[ -z "$args" ] || what="$what,\"args\":[${args#,}]"
	else
		[ $# -eq 1 ] || die "$usage"
		what="\"cmd\":\"$(esc "$1")\""
	fi
	alive
	[ -n "$id" ] || id=$(newid)
	id=$(plainid "$id") || exit 126
	line="{\"id\":\"$id\",$what"
	[ -z "$timeout" ] || line="$line,\"timeout\":\"$(esc "$timeout")\""
	[ -z "$cwd" ] || line="$line,\"cwd\":\"$(esc "$cwd")\""
	[ -z "$shell" ] || line="$line,\"shell\":\"$(esc "$shell")\""
	[ -z "$presets" ] || line="$line,\"preset\":[${presets#,}]"
	[ "$cmd" = run ] || line="$line,\"bg\":true"
	submit "$line}"
	if [ "$cmd" = start ]; then
		echo "$id"
		exit 0
	fi
	waitfor "$id" "$wait"
	;;
wait)
	wait=
	if [ "${1:-}" = -w ] && [ $# -ge 2 ]; then
		wait=$(seconds "$2") || exit 126
		shift 2
	fi
	[ $# -eq 1 ] || die "usage: pmq.sh wait [-w WAIT] ID"
	[ -f "$dir/jobs/$1.json" ] || alive
	waitfor "$1" "$wait"
	;;
tail)
	lines=40
	if [ "${1:-}" = -n ] && [ $# -ge 2 ]; then
		lines=$2
		shift 2
	fi
	[ $# -eq 1 ] || die "usage: pmq.sh tail [-n LINES] ID"
	[ -f "$dir/jobs/$1.log" ] || die "no output for '$1'"
	tail -n "$lines" "$dir/jobs/$1.log"
	if [ -f "$dir/jobs/$1.json" ]; then
		echo "[$1: $(field status "$dir/jobs/$1.json")]" >&2
	else
		echo "[$1: still running]" >&2
	fi
	;;
output)
	[ $# -eq 1 ] || die "usage: pmq.sh output ID"
	[ -f "$dir/jobs/$1.log" ] || die "no output for '$1'"
	cat "$dir/jobs/$1.log"
	;;
cancel)
	[ $# -eq 1 ] || die "usage: pmq.sh cancel ID"
	alive
	id="cancel-$(newid)"
	submit "{\"id\":\"$id\",\"cancel\":\"$(esc "$1")\"}"
	await "$id"
	message "$dir/jobs/$id.json" | sed 's/^pmq: //'
	[ "$(field status "$dir/jobs/$id.json")" = done ]
	;;
clean)
	alive
	id="clean-$(newid)"
	force=
	[ "${1:-}" != force ] || force=',"force":true'
	submit "{\"id\":\"$id\",\"clean\":true$force}"
	await "$id"
	message "$dir/jobs/$id.json" | sed 's/^pmq: //'
	[ "$(field status "$dir/jobs/$id.json")" = done ]
	;;
status)
	alive
	cat "$dir/status.json"
	;;
*)
	if command -v sed >/dev/null 2>&1; then
		sed -n '2,/^$/s/^# \{0,1\}//p' "$0"
	else
		echo "pmq.sh - run commands on the host through pmq; the top of $0 says how"
	fi
	[ "$cmd" = help ] || exit 126
	;;
esac
