#!/bin/sh
# Answers name_task. Print a name to rename the session; print nothing to keep its
# current name.

topic=$VAPOR_TERMINAL_TITLE

# Drop the status glyph clients put in front of their window title ("✳ ", "⠙ ").
case "$topic" in
  [A-Za-z0-9]*) ;;
  *" "*) topic=${topic#* } ;;
esac

# Codex appends " | <folder>"; the project is already in front.
folder=${VAPOR_TASK_CWD%/}
folder=${folder##*/}
topic=${topic%" | $folder"}

# Nothing useful yet: keep the current name.
case "$topic" in
  "" | "Claude Code" | "$folder") exit 0 ;;
esac

printf '%s · %s\n' "$VAPOR_TASK_PROJECT" "$topic"
