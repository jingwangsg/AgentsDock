#!/bin/zsh
# Keep the existing v2 packaging command on the same shipping path as the parity run.
exec "${0:A:h}/build_android.sh" "$@"
