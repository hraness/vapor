#!/bin/sh
# Runs for every task_lifecycle event. VAPOR_TRANSITION says what changed:
# created, state_changed, needs_you, idle, exited or renamed.

case "$VAPOR_TRANSITION" in
  needs_you) message="Needs you: $VAPOR_TASK_HEADLINE" ;;
  exited) message="Finished" ;;
  *) exit 0 ;;
esac
title="$VAPOR_TASK_TITLE ($VAPOR_TASK_PROJECT)"

if command -v osascript >/dev/null 2>&1; then
  # The text is passed as arguments, never pasted into the script, so a quote in a
  # session's name cannot break it.
  osascript -e 'on run argv' \
    -e 'display notification (item 1 of argv) with title (item 2 of argv)' \
    -e 'end run' "$message" "$title"
elif command -v notify-send >/dev/null 2>&1; then
  notify-send -- "$title" "$message"
fi
