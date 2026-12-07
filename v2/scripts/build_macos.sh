#!/bin/zsh
# Both public entry points must package the shipping React desktop UI.
exec "${0:A:h}/build_macos_webview.sh" "$@"
