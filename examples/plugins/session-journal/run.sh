#!/bin/sh
# Appends one line per change to journal-YYYY-MM-DD.md in this folder (plugins run from
# their own folder). Renames and bare state changes are left out to keep it readable.

case "$VAPOR_TRANSITION" in
  created) what="started in $VAPOR_TASK_CWD" ;;
  needs_you) what="waiting on you: $VAPOR_TASK_HEADLINE" ;;
  idle) what="finished a turn" ;;
  exited) what="ended ($VAPOR_TASK_STATE)" ;;
  *) exit 0 ;;
esac

printf -- '- %s **%s** (%s) %s\n' "$(date '+%H:%M')" "$VAPOR_TASK_TITLE" \
  "$VAPOR_TASK_PROVIDER" "$what" >> "journal-$(date '+%Y-%m-%d').md"
