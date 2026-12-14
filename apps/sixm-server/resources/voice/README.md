# SixM Voice

A native SixM port of pma-voice's optional-resource model, not a drop-in
FiveM script or a TeamSpeak plugin. No extra client install or voice port.

- On a new server, init installs voice alongside the other default resources.
- On an existing server, upgrade the server executable and copy this folder
  to the server's configured resources directory. Do not overwrite a custom policy.
- In the server console: start voice, stop voice, or restart voice.
- Set autostart = false in resource.toml to leave voice off at boot.
- Players hold N to talk (or the key they choose in Settings), use /voice for settings and
  /voicerange whisper, /voicerange normal, or /voicerange shout.
- Hot mic is off by default. Enable it in Voice chat settings, bind Hot mic on / off,
  or use `voice hotmic on` in F9 (use `off` to stop, or omit to toggle).
  HOT MIC means listening; SENDING means speech is going out. Menus do not mute it.
  Switching windows or losing the indicator closes automatic capture. Holding
  talk sends even quiet sounds. Speech detection can mistake background sounds for speech.
- The default ranges are 8, 30 and 60 metres. Edit the [voice] table and
  restart the resource to configure them. Each new session starts in normal mode.

Players see who is around them and inside their range with F11 (or the key
they choose in Settings) or /voicemap: a small map in the corner that turns
with them, lights whoever is talking, and lists the nearest. It only draws;
it takes no focus and no input. The server tells each player their range when
they change it, or when the map asks. It needs SixM's browser UI (WebView2). On
an older client it opens only with /voicemap, keeps north up and does not
show who is talking. An existing
server gets it only once this whole folder is copied over the old one: `init`
leaves files that are already there.

Players mute someone with the microphone next to their name in the player list
(needs the `roster` resource), or with `voice mute <id>` in F9. It is theirs
alone: the one muted is not told, and it ends with the session.

The server owns range, same-zone routing, rate limits, and switching the
relay on and off. SixM's native backend owns capture, playback, and player
preferences; Luau has no raw audio access and no way to re-enable a muted
microphone. Nothing records audio. Clients older than 129 that already
support SixM voice keep normal push-to-talk on upgraded servers. Build 129+
does not open audio on a server that does not advertise this resource.

This first port implements proximity modes; it does not yet implement
pma-voice's radio channels, calls, or FiveM scripting API. Build 130 uses wideband Opus in the same bounded datagram as the legacy
fallback. Only clients that advertise the decoder receive the enhancement;
older players can still use the previous 8 kHz audio.

Reference: https://github.com/AvarianKnight/pma-voice
