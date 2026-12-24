#!/bin/sh
# Stands in for the Antigravity CLI in tests, with messages as version 1.6.4 sends them.
# Started through a link whose name ends in "signed-out", it has no account.
case "$0" in *signed-out) out=1 ;; esac
case "$1" in
--version) echo 9.9.9; exit ;;
models)
  if [ $out ]; then echo "Error: Please sign in to view available models." >&2; exit 1; fi
  echo "some-model	Some Model"; exit ;;
esac

n=0
say() { printf '%s\n' "$1"; }
update() { say "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"s\",\"update\":$1}}"; }
text() { update "{\"sessionUpdate\":\"agent_message_chunk\",\"content\":{\"type\":\"text\",\"text\":\"$1\"}}"; }
answer() { say "{\"jsonrpc\":\"2.0\",\"id\":$n,\"result\":$1}"; }
end() { answer '{"stopReason":"end_turn"}'; }

while read -r line; do
  case "$line" in
  *'"method":"session/cancel"'*) answer '{"stopReason":"cancelled"}'; continue ;;
  *'"optionId":"use"'*)
    update "{\"sessionUpdate\":\"tool_call_update\",\"status\":\"completed\",$call,\"content\":[{\"type\":\"content\",\"content\":{\"type\":\"text\",\"text\":\"Opened Files\\n\\nNow in front:\\nsnapshot 1\"}}]}"
    text 'Files is open.'; end; continue ;;
  *'"outcome":{"optionId":"allow"'*)
    update '{"sessionUpdate":"tool_call_update","toolCallId":"c1","status":"completed","title":"echo hi > hello.txt","rawInput":{"toolSummary":"Create hello.txt"},"content":[{"type":"content","content":{"type":"text","text":"exit code 0"}}]}'
    text 'I created [hello.txt]('; text 'file:///home/me/hello.txt) with **hi**.'; end; continue ;;
  *'"outcome":{"optionId":"deny"'* | *'"outcome":"cancelled"'*)
    update '{"sessionUpdate":"tool_call_update","toolCallId":"c1","status":"failed","title":"echo hi > hello.txt"}'
    [ $quiet ] || text 'I left it.'; end; continue ;;
  esac
  n=$((n + 1))
  case "$line" in
  *'"method":"initialize"'*) answer '{"protocolVersion":1}' ;;
  *'"method":"authenticate"'*) answer '{}' ;;
  *'"method":"session/new"'*)
    if [ $out ]; then say "{\"jsonrpc\":\"2.0\",\"id\":$n,\"error\":{\"code\":-32000,\"message\":\"Authentication required\"}}"
    else answer '{"sessionId":"s"}'; fi ;;
  *"make a file"* | *"always only"*)
    text 'Let me do that.'
    case "$line" in *quietly*) quiet=1 ;; esac
    call='"toolCallId":"c1","kind":"execute","title":"echo hi","rawInput":{"CommandLine":"echo hi > hello.txt","toolSummary":"Create hello.txt"}'
    update "{\"sessionUpdate\":\"tool_call\",\"status\":\"in_progress\",$call}"
    options='{"optionId":"allow","kind":"allow_once"},{"optionId":"deny","kind":"reject_once"}'
    case "$line" in *"always only"*) options='{"optionId":"allow","kind":"allow_always"}' ;; esac
    say "{\"jsonrpc\":\"2.0\",\"id\":\"1\",\"method\":\"session/request_permission\",\"params\":{\"sessionId\":\"s\",\"toolCall\":{$call},\"options\":[$options]}}" ;;
  *"function"*)
    server=socklink; case "$line" in *"another function"*) server=other ;; esac
    read='"toolCallId":"r1","kind":"read","title":"File SKILL.md","locations":[{"path":"/x/.agents/skills/socklink/SKILL.md"}]'
    update "{\"sessionUpdate\":\"tool_call\",\"status\":\"in_progress\",$read}"
    update "{\"sessionUpdate\":\"tool_call_update\",\"status\":\"completed\",$read}"
    call='"toolCallId":"f1","name":"call_mcp_tool","kind":"execute","title":"MCP Tool open_app","rawInput":{"Arguments":{"name":"Files"},"ServerName":"'$server'","ToolName":"open_app"}'
    update "{\"sessionUpdate\":\"tool_call\",\"status\":\"in_progress\",$call}"
    say "{\"jsonrpc\":\"2.0\",\"id\":\"1\",\"method\":\"session/request_permission\",\"params\":{\"sessionId\":\"s\",\"toolCall\":{$call},\"options\":[{\"optionId\":\"use\",\"kind\":\"allow_once\"},{\"optionId\":\"deny\",\"kind\":\"reject_once\"}]}}" ;;
  *"take forever"*) text 'Hm' ;;
  *"crash"*) exit 3 ;;
  *) text "Request $n"; end ;;
  esac
done
