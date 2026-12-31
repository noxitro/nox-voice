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

deny() {
  echo "push-guard: $1" >&2
  echo "  自分で設定を変えずに、ユーザーに導入か更新を頼む (github-templates の README「手元で有効にする」)。" >&2
  exit 2
}

# フックの中のコマンドを動かせなかったとき (メモリ不足など) は、どの入力でも止める。空になった値を「push と関係しない」や
# 「共通のフックが無い」と読むと、確認も検査もせずに通してしまう。
retry() {
  echo "push-guard: フックの中のコマンドを動かせず、$1を読めなかった (メモリ不足など)。" >&2
  echo "  少し待ってから、同じ操作をもう一度行う。続くようならユーザーに伝える。" >&2
  exit 2
}

# 終了コード $1 が git の答えなら真 (0 は値がある、1 と 128 は値が無いか読めない)。ほかは git を動かせなかったとき。
# git の入っていない環境は、共通のフックが無いときと同じに扱う (止め続けると、git を入れることもできない)。
answered() {
  case $1 in 0 | 1 | 128) return 0 ;; esac
  ! command -v git >/dev/null
}

# Claude Code は必ず JSON を渡す。空なのは、cat を動かせなかったとき。
if ! input=$(cat) || [ -z "$input" ]; then retry "入力"; fi

# 本体が無いときに止める範囲。本体の判定とは別で、入口を配ったあとは変えない。
push_related() {
  case "$input" in
    *push*|*send-pack*|*gh*api*|*commit_files*|*create_or_update_file*|*delete_file*|*create_commit*|*update_file*) return 0 ;;
  esac
  return 1
}

# --type=path で、~ と ~user を git と同じに展開させる。
hp=$(git config --type=path core.hooksPath 2>/dev/null || git config core.hooksPath 2>/dev/null)
answered $? || retry "core.hooksPath の設定"
if [ -z "$hp" ]; then
  push_related || exit 0
  deny "core.hooksPath が設定されていない (共通のフックが入っていない) ので、push を確かめられない。"
fi
case "$hp" in
  /* | [A-Za-z]:[\\/]* | '~'*) ;;
  *)
    top=$(git rev-parse --show-toplevel 2>/dev/null)
    answered $? || retry "リポジトリの最上位の場所"
    hp="$top/$hp"
    ;;
esac
case "$hp" in '~/'*) hp="${HOME:-}${hp#\~}" ;; esac
body="${hp%/}/../claude-hooks/push-guard.sh"
if [ ! -f "$body" ]; then
  push_related || exit 0
  deny "push-guard の本体 ($body) が無い。github-templates を更新する (git -C <github-templates> pull)。"
fi

printf '%s' "$input" | bash "$body"
