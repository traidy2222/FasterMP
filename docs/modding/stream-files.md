# Stream data for script authors

Do not add stream/ to client scripts or UI file lists. These files are not
part of the resource bundle. There is no script API for opening, mounting,
executing or approving downloads. Handle players with no content gracefully:
a player who refused the files, or whose game already drew the texture, sees
the game's own.

What is sent is [explained for hosts](../hosting/stream-files.md). Only
texture dictionaries, `.ztd`, are sent, and each replaces a game texture of the
same name for the player while they are on the server. A name the game does not
have is not added. Any other file in `stream/` is left on the server.

Use short ASCII names (letters, digits, underscore, hyphen), one extension:
`.ztd`. Example: stream/liveries/police.ztd. No links or archives. Up to 8
components, 80 bytes each, 180 bytes relative; 1,024 files across all
resources, 128 MB each, 16 GB total. Empty files are rejected. SHA-256 checks
integrity only. Never treat cached bytes as trusted.

A file must be built as the game's own are (a resource file with an `RSC8`
header). The server refuses the resource when one fails the check, with the
reason. The header is 16 bytes: `RSC8`, a version word (`0x1F03` is the one
known to load), the system section's size and the graphics section's size, with
flags in the low bits. The file's length is 16 plus both sizes, and a section
above 64 KB must be a whole number of 64 KB blocks (pad it with zeros): such a
file that was not padded crashed the game.
