# Local sparring diagnostic

Isolated loopback-only server with a single consenting on-foot tester. No port forwarding.
Never use a shared host. Spar sends real in-game damage. Before starting, set
SIXM_FIGHT_PEER to the consenting local game's verified 64-hex public key
(not private key material). Missing, guest or mismatched identities fail closed.
The pin checks identity, not physical location. Keep the host isolated.
HP lines distinguish requested damage from clamped loss; applied rows retain
requested damage for matching. Ordinary bot options are ignored.
Run one at a time with a literal loopback socket in place of SOCKET:

    sixm-server bot SOCKET --isolated-fight --spar --lag 0 --loss 0
    sixm-server bot SOCKET --isolated-fight --echo-fight

Fresh ordinary bot admission. Other bot options ignored. Session lasts 60 s after
first peer state (90 s overall timeout); hold still after 55 s for final readings.
Spar follows 1.2 m ahead; miss, contact, contact every 2.5 s for three cycles,
then receive only. Lag (0..1000 ms) delays outbound semantic samples, loss
(0..100 percent) skips samples by deterministic accumulator, not actual network
traffic or lifecycle notifications. Echo delays latest observed on-foot motion,
pose and swings by 150 ms plus lag, offsets 2 m to the right, maps the pair's
roles, never echoes damage. Visual inspection only. No visibility proof.

    python -B tools/test_fight_check.py
    python -B tools/fight-check.py game.log bot.log

Supply separate UTF-8, single-session same-host traces. Structured line format:

    FIGHT unix_ms event action_id_or_- target damage bone
    FIGHT unix_ms end - - own_hp observed_peer_hp

Targets: game, bot, none. Events: throw, shown, sent, applied; use 0 -1
for swings. Log shown only on confirmed display. Received is not shown.
Same direction, action, target and hit values must pair uniquely within 2 s,
with sent following throw within 1 s. Shown over 250 ms is reported separately.
Ambiguity, dropped cues, unknown endpoints and legacy-only evidence fail.
This is a trace consistency test, not a test of actual animation or health
causality. Stock game lacks these rows; headless bot cannot prove display.
Never relabel received as shown. A fully scored two-way run needs independent
render evidence and matched end observations, not available in this patch.
