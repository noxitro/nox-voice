#!/bin/bash
# Claude Code の PreToolUse フックの入口。判定の本体は noxitro/github-templates の claude-hooks/push-guard.sh で、
# 共通の git フック (core.hooksPath が指す git-hooks/) の隣にある claude-hooks/ から呼ぶ。
# 本体を直すときは github-templates だけを直せばよく、この入口は各リポジトリで配り直さない。
#
# 入口と本体の約束 (変えると全リポジトリの入口を配り直すことになる):
#   - 本体は <core.hooksPath>/../claude-hooks/push-guard.sh にある。
#   - 入力 (フックの JSON) をすべて標準入力でそのまま渡す。何を見るかは本体が決める (入口では選ばない)。
#   - 本体の終了コードと標準出力・標準エラーをそのまま返す。
#
# 本体が見つからないとき (共通のフックが入っていない、github-templates が古い) は、push に関係しうる入力だけを止める。
# ほかを止めると、復旧のための git clone などまで止まるため。
set -uo pipefail

input=$(cat)

deny() {
  echo "push-guard: $1" >&2
  echo "  自分で設定を変えずに、ユーザーに導入か更新を頼む (github-templates の README「手元で有効にする」)。" >&2
  exit 2
}

# 本体が無いときに止める範囲。本体の判定とは別で、入口を配ったあとは変えない。
push_related() {
  case "$input" in
    *push*|*send-pack*|*gh*api*|*commit_files*|*create_or_update_file*|*delete_file*|*create_commit*|*update_file*) return 0 ;;
  esac
  return 1
}

# --type=path で、~ と ~user を git と同じに展開させる。
hp=$(git config --type=path core.hooksPath 2>/dev/null || git config core.hooksPath 2>/dev/null || true)
if [ -z "$hp" ]; then
  push_related || exit 0
  deny "core.hooksPath が設定されていない (共通のフックが入っていない) ので、push を確かめられない。"
fi
case "$hp" in
  /* | [A-Za-z]:[\\/]* | '~'*) ;;
  *) hp="$(git rev-parse --show-toplevel 2>/dev/null)/$hp" ;;
esac
case "$hp" in '~/'*) hp="${HOME:-}${hp#\~}" ;; esac
body="${hp%/}/../claude-hooks/push-guard.sh"
if [ ! -f "$body" ]; then
  push_related || exit 0
  deny "push-guard の本体 ($body) が無い。github-templates を更新する (git -C <github-templates> pull)。"
fi

printf '%s' "$input" | bash "$body"
