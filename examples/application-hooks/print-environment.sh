#!/usr/bin/env bash
# Print only documented launch metadata, never the entire process environment.
set -eu
case "${1-}" in
	start|stop) phase=$1 ;;
	*) printf 'Usage: %s start|stop\n' "$0" >&2; exit 2 ;;
esac
printf 'phase=%s\n' "$phase"
for name in \
	MOONSHINE_APP_ID MOONSHINE_APP_NAME MOONSHINE_SESSION_ID \
	MOONSHINE_CLIENT_WIDTH MOONSHINE_CLIENT_HEIGHT \
	MOONSHINE_CLIENT_FRAMERATE MOONSHINE_CLIENT_FPS MOONSHINE_CLIENT_HDR \
	MOONSHINE_CLIENT_AUDIO_CONFIGURATION MOONSHINE_CLIENT_AUDIO_CHANNELS \
	MOONSHINE_CLIENT_AUDIO_CHANNEL_MASK MOONSHINE_CLIENT_VRR \
	SUNSHINE_APP_ID SUNSHINE_APP_NAME SUNSHINE_CLIENT_WIDTH \
	SUNSHINE_CLIENT_HEIGHT SUNSHINE_CLIENT_FPS SUNSHINE_CLIENT_HDR \
	SUNSHINE_CLIENT_AUDIO_CONFIGURATION; do
	if [[ -v $name ]]; then
		printf '%s=%q\n' "$name" "${!name}"
	else
		printf '%s=<unset>\n' "$name"
	fi
done
