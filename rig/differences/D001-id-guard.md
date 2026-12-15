# D001 — Live Network ID Wrap Collision Guard (`IdGuard`, Wall 4)

- **Area:** `zombie.network.IsoObjectID.allocateID()`
- **Vanilla 42.22.2 behavior:** Increments `short nextId` (skipping `-1`) without checking `idToObjectMap.containsKey(nextId)`. After 65,535 allocations, newly spawned zombies silently overwrite still-live zombies in `ServerMap.zombieMap` (62/63 overwritten in stock wrap test).
- **Knox behavior:** Follows the exact stock `i16` order (verified by `id_alloc/stock_i16_wrap_skip_minus_one`), and when `IdGuard` is active skips any ID currently occupied in `idToObjectMap`. In the native engine (`knox-sim` / `knox-region`), internal entity IDs are 32-bit `u32` via `LentState` blocks.
- **Reason:** Deliberate bugfix — vanilla behavior corrupts live world state on long-running high-population servers.
