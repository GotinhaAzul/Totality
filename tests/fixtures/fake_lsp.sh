#!/bin/bash
# Minimal language server for the LSP gate tests: any text containing TOT_BAD
# gets one type error, everything else is clean.
# JSON-RPC Content-Length is in bytes, not locale-dependent characters.
export LC_ALL=C
send() {
  local body="$1"
  printf 'Content-Length: %s\r\n\r\n%s' "${#body}" "$body"
}
while true; do
  len=""
  while IFS= read -r line; do
    line="${line%$'\r'}"
    [ -z "$line" ] && break
    case "$line" in
      *ength:*) len="${line#*:}"; len="${len# }" ;;
    esac
  done
  [ -z "$len" ] && exit 0
  # `read -N` is a bash 4 option (macOS ships bash 3.2), and `head -c` may
  # over-read and discard the next message on BSD. `read -n` is available in
  # bash 3.2 and reads exactly the body.
  IFS= read -r -n "$len" body || exit 0
  case "$body" in
    *'"method":"initialize"'*)
      id=1
      [[ "$body" =~ \"id\":([0-9]+) ]] && id="${BASH_REMATCH[1]}"
      send "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{}}}"
      ;;
    *'"method":"textDocument/didOpen"'*|*'"method":"textDocument/didChange"'*)
      uri=""
      [[ "$body" =~ \"uri\":\"([^\"]+)\" ]] && uri="${BASH_REMATCH[1]}"
      if [[ "$body" == *TOT_BAD* ]]; then
        send "{\"jsonrpc\":\"2.0\",\"method\":\"textDocument/publishDiagnostics\",\"params\":{\"uri\":\"$uri\",\"diagnostics\":[{\"range\":{\"start\":{\"line\":0,\"character\":0}},\"severity\":1,\"code\":\"E0308\",\"message\":\"mismatched types\"}]}}"
      else
        send "{\"jsonrpc\":\"2.0\",\"method\":\"textDocument/publishDiagnostics\",\"params\":{\"uri\":\"$uri\",\"diagnostics\":[]}}"
      fi
      ;;
    *)
      if [[ "$body" =~ \"id\":([0-9]+) ]]; then
        send "{\"jsonrpc\":\"2.0\",\"id\":${BASH_REMATCH[1]},\"result\":null}"
      fi
      ;;
  esac
done
