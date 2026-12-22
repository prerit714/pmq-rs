#!/usr/bin/env sh
# Install pmq-rs: clone (or update) the source, build it, put it on your PATH.
#
#   sh install.sh
#   curl -fsSL https://raw.githubusercontent.com/prerit714/pmq-rs/main/install.sh | sh
#
# Override any of these with environment variables:
#
#   PMQ_RS_REPO  git URL to clone       (default: https://github.com/prerit714/pmq-rs.git)
#   PMQ_RS_SRC   where the source goes  (default: ~/.local/share/pmq-rs)
#   PMQ_RS_BIN   where the program goes (default: ~/.local/bin)
set -eu

die() {
	echo "install.sh: $*" >&2
	exit 1
}

[ -n "${HOME:-}" ] || die "HOME is not set, so there is nowhere to install to; set PMQ_RS_SRC and PMQ_RS_BIN, and HOME"

REPO="${PMQ_RS_REPO:-https://github.com/prerit714/pmq-rs.git}"
SRC="${PMQ_RS_SRC:-$HOME/.local/share/pmq-rs}"
BIN="${PMQ_RS_BIN:-$HOME/.local/bin}"

# Nothing is taken for granted: every tool used below is looked for first.
missing=
for tool in git cargo mkdir cp mv grep; do
	command -v "$tool" >/dev/null 2>&1 || missing="$missing $tool"
done
if [ -n "$missing" ]; then
	echo "install.sh: these tools are needed but were not found:$missing" >&2
	case " $missing " in
	*" cargo "*) echo "    cargo comes with Rust: https://rustup.rs" >&2 ;;
	esac
	case " $missing " in
	*" git "*) echo "    git: https://git-scm.com/downloads" >&2 ;;
	esac
	exit 1
fi

# cargo is there; is it new enough? 1.89 is the oldest that builds pmq-rs.
version=$(cargo --version 2>/dev/null) || die "cargo is installed but does not run: try 'cargo --version'"
number=${version#cargo }
number=${number%% *}
major=${number%%.*}
minor=${number#*.}
minor=${minor%%.*}
case "$major$minor" in
*[!0-9]* | "") echo "==> could not read the version in '$version'; trying the build anyway" ;;
*)
	if [ "$major" -lt 1 ] || { [ "$major" -eq 1 ] && [ "$minor" -lt 89 ]; }; then
		die "cargo $number is too old; pmq-rs needs Rust 1.89 or later (run 'rustup update')"
	fi
	;;
esac

# The folder a path is in, without `dirname`.
parent() {
	case $1 in
	*/*) printf '%s\n' "${1%/*}" ;;
	*) printf '.\n' ;;
	esac
}

# 1. Clone, or fast-forward an existing clone.
if [ -d "$SRC/.git" ]; then
	echo "==> updating $SRC"
	git -C "$SRC" pull --ff-only || die "could not update $SRC; fix it, or remove it to clone again"
else
	[ ! -e "$SRC" ] || die "$SRC exists but is not a git clone; remove it, or set PMQ_RS_SRC to another place"
	echo "==> cloning $REPO into $SRC"
	mkdir -p "$(parent "$SRC")"
	git clone "$REPO" "$SRC" || die "could not clone $REPO"
fi

# 2. Build the single program. --locked builds with the versions in Cargo.lock.
echo "==> building (a few minutes the first time)"
(cd "$SRC" && cargo build --release --locked) || die "the build failed; the messages above say why"
[ -f "$SRC/target/release/pmq-rs" ] || die "the build left no program at $SRC/target/release/pmq-rs"
mkdir -p "$BIN"
# Copy beside the target and rename, so a running pmq-rs is replaced safely.
cp "$SRC/target/release/pmq-rs" "$BIN/pmq-rs.new" || die "could not write to $BIN"
mv -f "$BIN/pmq-rs.new" "$BIN/pmq-rs" || die "could not replace $BIN/pmq-rs"
echo "==> installed $BIN/pmq-rs"

# 3. Put $BIN on the user's PATH, once, in the startup file of their shell.
case ":$PATH:" in
*":$BIN:"*)
	echo "==> $BIN is already on your PATH"
	;;
*)
	shell=${SHELL:-sh}
	case "${shell##*/}" in
	zsh) rc="$HOME/.zshrc" line="export PATH=\"$BIN:\$PATH\"" ;;
	bash) rc="$HOME/.bashrc" line="export PATH=\"$BIN:\$PATH\"" ;;
	fish) rc="$HOME/.config/fish/config.fish" line="fish_add_path \"$BIN\"" ;;
	*) rc="$HOME/.profile" line="export PATH=\"$BIN:\$PATH\"" ;;
	esac
	if [ -f "$rc" ] && grep -qF "$line" "$rc"; then
		echo "==> $rc already adds $BIN to your PATH"
	else
		mkdir -p "$(parent "$rc")"
		printf '\n# added by pmq-rs install.sh\n%s\n' "$line" >>"$rc"
		echo "==> added $BIN to your PATH in $rc"
	fi
	echo "    open a new terminal, or run:  $line"
	;;
esac

echo "==> done. Try:  pmq-rs --help   |   pmq-rs docs"
