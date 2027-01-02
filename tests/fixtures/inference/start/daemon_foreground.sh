#!/bin/sh
# A CLI with a `daemon start` subcommand that supports --foreground.
if [ "$1" = "daemon" ] && [ "$2" = "start" ] && [ "$3" = "--help" ]; then
  echo "Start the daemon"
  echo "FLAGS"
  echo "  --foreground   Run in the foreground"
elif [ "$1" = "daemon" ] && [ "$2" = "--help" ]; then
  echo "Manage the local daemon"
  echo "COMMANDS"
  echo "  start    Start the daemon"
  echo "  stop     Stop the daemon"
  echo "  status   Show daemon status"
else
  echo "USAGE"
  echo "  tool <command>"
  echo "COMMANDS"
  echo "  daemon   Manage the local daemon"
fi
