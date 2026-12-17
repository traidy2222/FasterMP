# DECORATOR

| hash | name | signature | status | notes |
|---|---|---|---|---|
| 64E3C88D01D91B9F | DECOR_SET_BOOL | bool DECOR_SET_BOOL(Entity entity, uint32_t name, bool value) | ours | title+0x3CDA1B0. Round trip with DECOR_GET_BOOL on a type-2 decorator. Live 2026-12-08 on the player. |
| AD59F6F01770B280 | DECOR_SET_INT | bool DECOR_SET_INT(Entity entity, uint32_t name, int value) | ours | title+0x3CDA220. The decorator data is an extension on the entity (looked up by type id *(title+0x9DC6254) under the entity's lock). 4242 set on the player read back with DECOR_GET_INT. Live 2026-12-08 on the player. |
| C7E1919B2766AE15 | _DECOR_SET_UINT64 | bool _DECOR_SET_UINT64(Entity entity, uint32_t name, uint64_t value) | untested | title+0x3CDA290 -> title+0x3CDAD00, between DECOR_SET_INT and DECOR_SET_STRING. Slots v i q: a 64-bit value. Live: returns true and DECOR_EXIST_ON becomes true for any registered type, but _DECOR_GET_UINT64 read 0 (type number unknown). |
| 00850203F98E3E5C | DECOR_SET_STRING | bool DECOR_SET_STRING(Entity entity, uint32_t name, uint32_t value_hash) | untested | title+0x3CDA300. Takes a 32-bit value (a string's hash, as FiveM stores string decorators), not a string. Returned true on a type-2 name but _DECOR_GET_STRING read 0: the right type number is not known yet. |
| CB9B2320262E3240 | DECOR_EXIST_ON | bool DECOR_EXIST_ON(Entity entity, uint32_t name) | ours | title+0x3CDA370. True after a set, false after DECOR_REMOVE. Live 2026-12-08 on the player. |
| 8E544E68210C0E4F | DECOR_GET_BOOL | bool DECOR_GET_BOOL(Entity entity, uint32_t name) | ours | title+0x3CDA3D0. Live 2026-12-08 on the player. |
| 889D0264BB249D8D | DECOR_GET_INT | int DECOR_GET_INT(Entity entity, uint32_t name) | ours | title+0x3CDA430. Live 2026-12-08 on the player. |
| 6B9D823F6721FBB8 | _DECOR_GET_UINT64 | Any _DECOR_GET_UINT64(Entity entity, uint32_t name) | untested | title+0x3CDA490 -> title+0x3CDAA40 (reads with title+0x5CBFD30 into a 64-bit value), after DECOR_GET_INT. |
| 3B4DC664B99D2889 | _DECOR_GET_STRING | int _DECOR_GET_STRING(Entity entity, uint32_t name) | untested | title+0x3CDA4F0 -> title+0x3CDA9C0 (reads a 32-bit value with title+0x267EA20): the value DECOR_SET_STRING stores, likely. |
| 59921BFD86FE1993 |  | slots `-` -> `-` |  | title+0x3cda550 |
| 3F960D8D8DCAAD87 | DECOR_IS_REGISTERED_AS_TYPE | bool DECOR_IS_REGISTERED_AS_TYPE(uint32_t name, int type) | ours | title+0x3CDA590. True once DECOR_REGISTER took (false while the registry was locked). Live 2026-12-08 on the player. |
| 973E4D2E393FF19E | _DECOR_LOCK_REGISTRATION | void _DECOR_LOCK_REGISTRATION() | ours | title+0x3CDA5F0 -> title+0x3CDA950: sets the registry lock byte title+0x92DF760. After it DECOR_REGISTER does nothing. Live 2026-12-08 on the player. |
| 7748093DBA78C8B0 | _DECOR_REGISTER_NETWORKED | void _DECOR_REGISTER_NETWORKED(uint32_t name, int type, bool networked) | ours | title+0x3CDA630 -> title+0x3CDA930 -> title+0x267EFD0 on the registry at *(title+0x92DF768), unless the lock byte title+0x92DF760 is set. The third argument is the networked (replicated) flag; DECOR_REGISTER passes true. |
| B1C3C94CF4DAC29B | DECOR_REGISTER | void DECOR_REGISTER(uint32_t name, int type) | ours | title+0x3CDA690 -> title+0x3CDA920: _DECOR_REGISTER_NETWORKED(name, type, true), so every decorator is registered as networked (the flag is kept but this build has no network to act on it). The name is a 32-bit hash (joaat), not a string. Types 2 bool and 3 int checked; 1 to 7 all register. Does nothing while the registry is locked (the story locks it): call _DECOR_UNLOCK_REGISTRATION first. Live 2026-12-08 on the player. |
| B6D82EB7FC834996 | _DECOR_UNLOCK_REGISTRATION | void _DECOR_UNLOCK_REGISTRATION() | ours | title+0x3CDA6E0 -> title+0x3CDA910: clears the registry lock. The story leaves the registry locked in free roam: a mod must call this before DECOR_REGISTER, then may lock it again. Live 2026-12-08 on the player. |
| 85F775E2D4580A78 | DECOR_REMOVE | bool DECOR_REMOVE(Entity entity, uint32_t name) | ours | title+0x3CDA720. Live 2026-12-08 on the player. |
| 3F7352F891FCAF8B |  | slots `i` -> `-` |  | title+0x3cda780 |
| D7B73299BFA908E6 | _DECOR_IS_STRING_EQUAL | bool _DECOR_IS_STRING_EQUAL(Entity entity, uint32_t name, uint32_t value_hash) | untested | title+0x3CDA7D0 -> title+0x3CDA840: reads like _DECOR_GET_STRING and compares with the third argument. |
| 030D885829952274 |  | slots `q` -> `q` |  | title+0x3ddf0f0 |
| ED16F67F17EC96DA |  | slots `q` -> `q` |  | title+0x3ddf140 |
| E45695FB6E92CCDA |  | slots `q` -> `-` |  | title+0x3ddf210 |
