#!/bin/bash
# Runs one base64-encoded command line, then ends the output with its exit status.
IFS= read -r command
bash -c "$(base64 -d <<<"$command")" 2>&1
printf '%03d' "$?"
