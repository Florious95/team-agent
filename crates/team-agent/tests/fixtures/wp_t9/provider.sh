#!/bin/sh
set -eu
# Every program on the route is private. Discovery probes do not count as launches.
name=${0##*/}
dir=${0%/*}/../records
{ for arg do printf '%s\0' "$arg"; done; } > "$dir/../calls/$name.$$"
case "$name:$*" in
  grok:--version) echo 'grok 0.2.11 (abc123)'; exit 0;;
  "kiro-cli:agent validate --path "*) test -s "$4"; exit $?;;
  kiro-cli:--version) echo 'kiro-cli 2.28.0'; exit 0;;
  grok:models) printf '%s\n' 'You are logged in with grok.com.' 'Default model: mock' 'Available models:' '- mock (default)'; exit 0;;
  "kiro-cli:chat --list-models --format json") printf '%s\n' '{"default_model":"mock","models":[{"model_id":"mock","model_name":"Fixture","context_window_tokens":8192}]}'; exit 0;;
  *:--version) echo "$name 1.0.0"; exit 0;;
  "copilot:mcp list"*) exit 0;;
  pi:--list-models*) printf '%s\n' 'provider model context max-out thinking images' 'anthropic claude-sonnet-4-6 200k 32k yes yes'; exit 0;;
esac
role=worker
[ ! -f "$dir/../leader.sh" ] || role=leader
case " $* " in *" --name copy "*) role=copy;; esac
dest="$dir/$name.$role"
{ printf '%s\0' "$PWD" "${HOME-}" "${TEAM_AGENT_ID-<unset>}" "${TEAM_AGENT_AGENT_ID-<unset>}" "${TEAM_AGENT_OWNER_TEAM_ID-<unset>}" "${TEAM_AGENT_WORKSPACE-<unset>}" "${TEAM_AGENT_LEADER_PROVIDER-<unset>}" "${TEAM_AGENT_LEADER_SESSION_UUID-<unset>}" "${CLAUDECODE-<unset>}" "${PI_SESSION_ID-<unset>}" "${COPILOT_CUSTOM_INSTRUCTIONS_DIRS-<unset>}" "${COPILOT_DISABLE_TERMINAL_TITLE-<unset>}" "${KIRO_CHAT_UI-<unset>}" "${GROK_API_KEY-<unset>}" "${XAI_API_KEY-<unset>}"; for arg do printf '%s\0' "$arg"; done; } > "$dest.$$"
case "$name" in grok|kiro-cli)
  for f in "$PWD"/.grok/config.toml "$PWD"/.kiro/agents/*.json; do [ ! -f "$f" ] || cp "$f" "$dest.config"; done;;
esac
mv "$dest.$$" "$dest"
[ "$role" != leader ] || exit 0
case "$name" in
 claude) printf '%s\n' 'Claude Code' '────────────────────────────────────────' '❯' '────────────────────────────────────────';;
 copilot) printf '%s\n' '❯' ' / commands · ? help';;
 *) printf '%s\n' "$name ready";;
esac
exec sleep 25
