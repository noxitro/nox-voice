#!/bin/bash
# Claude Code の SessionStart フックの入口。github-templates を取ってくるところまでをここで行い、
# その先は github-templates の claude-hooks/session-start.sh (本体) に任せる。
# 本体を直すときは github-templates だけを直せばよく、この入口は各リポジトリで配り直さない。
#
# Claude Code on the web: github-templates を ~/.config/nox/github-templates に clone (あれば更新) して、本体を呼ぶ。
# 手元: 共通のフックとして入れた github-templates (core.hooksPath の親) を、6 時間に 1 回まで fast-forward で更新する。
#   main をチェックアウトしていて、追跡しているファイルに変更が無いときだけ。手元での導入は README の手順で行う。
# どれが失敗してもセッションは止めない。
set -uo pipefail

# フックは同期で走るので、GitHub の応答が止まったときにセッションの開始を待たせ続けない。
# Windows の timeout.exe など、GNU の timeout でないものは使わない (構文が違い、常に失敗するため)。
limited() {
  if timeout --version >/dev/null 2>&1; then timeout "$@"; else shift; "$@"; fi
}

# 手元で知らせたいことは標準出力に書く (SessionStart の標準出力は Claude の文脈に入る)。
notice() { echo "session-start: $1"; }

if [ "${CLAUDE_CODE_REMOTE:-}" != "true" ]; then
  hp=$(git config --global --type=path core.hooksPath 2>/dev/null) || exit 0
  hp="${hp//\\//}"
  case "$hp" in '~/'*) hp="${HOME:-}${hp#\~}" ;; esac
  case "$hp" in */git-hooks | */git-hooks/) ;; *) exit 0 ;; esac
  dir="${hp%/}"
  dir="${dir%/git-hooks}"
  [ -d "$dir/.git" ] || exit 0
  stamp="$dir/.git/nox-session-start-fetch"
  # 前回の取得からの経過秒数。stat が使えない (GNU でない) ときは毎回取りに行く。
  # find -mmin は、PATH によっては Windows の find.exe になり誤判定するので使わない。
  last=$(stat -c %Y "$stamp" 2>/dev/null) || last=0
  case "$last" in '' | *[!0-9]*) last=0 ;; esac
  if [ $(($(date +%s) - last)) -ge 21600 ] &&
    [ "$(git -C "$dir" symbolic-ref --quiet --short HEAD 2>/dev/null)" = main ] &&
    [ -z "$(git -C "$dir" status --porcelain --untracked-files=no 2>/dev/null)" ]; then
    # 打ち切るのは取得だけ (途中で止めても作業ツリーは変わらない)。fast-forward は手元で終わるので打ち切らない。
    # 記録は取得できたときだけ残す (オフラインで失敗したら、次のセッションでまた試す)。
    if limited 15 git -C "$dir" fetch -q origin main 2>/dev/null; then
      touch "$stamp" 2>/dev/null || true
      git -C "$dir" merge -q --ff-only FETCH_HEAD >/dev/null 2>&1 ||
        notice "github-templates ($dir) を fast-forward で更新できなかった。ユーザーに git pull を頼む"
    fi
  fi
  [ -f "$dir/claude-hooks/push-guard.sh" ] ||
    notice "github-templates ($dir) に claude-hooks/ が無く、push は止まる。ユーザーに更新 (main で git pull) を頼む"
  exit 0
fi

dir="$HOME/.config/nox/github-templates"
if [ -d "$dir/.git" ]; then
  limited 60 git -C "$dir" pull -q --ff-only || echo "session-start: github-templates の更新に失敗した。手元の版で続ける" >&2
else
  # 途中で打ち切られた clone を残すと、次回以降は「取得済み」と見なされて壊れたまま使われるので、
  # 一時ディレクトリに取ってから置き換える。
  # $dir が .git の無いディレクトリとして残っていると、mv がその中へ移して成功扱いになるので先に消す。
  # ここはこのフック専用の置き場で、手で置いたものを残す必要は無い。
  mkdir -p "$(dirname "$dir")"
  tmp="$dir.tmp.$$"
  rm -rf "$tmp"
  if limited 60 git clone -q --depth 1 https://github.com/noxitro/github-templates "$tmp" && rm -rf "$dir" && mv "$tmp" "$dir"; then
    :
  else
    rm -rf "$tmp"
    echo "session-start: github-templates の取得に失敗した。フックは無効のまま" >&2
    exit 0
  fi
fi

if [ -f "$dir/claude-hooks/session-start.sh" ]; then
  bash "$dir/claude-hooks/session-start.sh"
else
  # 本体が無い版の github-templates (この入口より古い) では、以前と同じ手順をここで行う。
  cd "${CLAUDE_PROJECT_DIR:-.}" 2>/dev/null || true
  sh "$dir/git-hooks/install.sh" || echo "session-start: install.sh が失敗した。フックは無効のまま" >&2
  sh "$dir/git-hooks/install-gitleaks.sh" >/dev/null ||
    echo "session-start: gitleaks の取得か検証に失敗した。組み込みパターンのみで検査する" >&2
fi
exit 0
