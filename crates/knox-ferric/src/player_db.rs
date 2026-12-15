//! knox-frontdoor's C2 ask (`KNOX_FERRIC_PLAYERDB_COMMIT=1`; off by default, and then nothing is
//! registered, so the stock path is unchanged).
//!
//! 42.22.2's `ServerPlayerDB` holds one SQLite connection with autocommit off
//! (`PlayerDBHelper.create` calls `setAutoCommit(false)`). Its private `create()`, run once from
//! the constructor, reads `getMetaData().getColumns("networkPlayers", "steamid")` and never
//! commits, and `serverLoadNetworkCharacter(int, String)` (a player joining,
//! `GameServer.receivePlayerConnect` and `PlayerInventoryPacket`) does the same with its `SELECT`.
//! Each leaves a read transaction open, so the server holds a SQLite SHARED lock on `players.db`
//! until it next saves a player, and another process cannot write the file ("database is
//! locked"). The front door's crossing test copies a player's row into the next server's
//! `players.db`, and that write failed (14:58Z cross run).
//!
//! The save leaves a read open as well (knox-frontdoor's second ask, border run 3, 19:47Z):
//! `serverUpdateNetworkCharacterInt` commits at offset 310 while its `SELECT id` is still active
//! and closes that statement only at 366/379, after sqlite-jdbc's `commit()` has run its new
//! `begin`; SQLite keeps that read until the connection's next COMMIT, so a server that players
//! have just left holds `players.db` until someone arrives (174 s in that run, and all 22 copies
//! into it failed). `getNetworkUserSteamID` (a new user, from `ServerWorldDatabase.addUser`) has
//! the same order: commit at 118, statement closed at 134.
//!
//! With the flag, each of those four methods is followed by `conn.commit()` on the same object.
//! No data changes: only reads are open at those points. The other user of the connection is the
//! `ServerPlayersVehicles` thread's `process()`, whose every save is one `SELECT`, one `UPDATE` or
//! `INSERT`, then `commit()` (rollback on an exception). A commit from this hook between that
//! write and its own commit makes that one statement durable sooner, never half a save.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::jni::{Env, FieldId, JObject, MethodId};

pub const FLAG: &str = "KNOX_FERRIC_PLAYERDB_COMMIT";

/// The methods followed by a commit (42.22.2 `javap -p`): owner, name, descriptor. All four are
/// instance methods of `ServerPlayerDB` and use its one `conn`.
pub const HOOKS: [(&str, &str, &str); 4] = [
    ("zombie/savefile/ServerPlayerDB", "create", "()V"),
    ("zombie/savefile/ServerPlayerDB", "serverLoadNetworkCharacter", "(ILjava/lang/String;)Lzombie/characters/IsoPlayer;"),
    ("zombie/savefile/ServerPlayerDB", "serverUpdateNetworkCharacterInt", "(Lzombie/savefile/ServerPlayerDB$NetworkCharacterData;)V"),
    ("zombie/savefile/ServerPlayerDB", "getNetworkUserSteamID", "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;"),
];

/// Results names, in `HOOKS` order.
pub const SITES: [&str; 4] = ["create", "load", "save", "steamid"];

/// What to register: both hooks when the flag is exactly "1", otherwise nothing.
pub fn hooks(flag: Option<&str>) -> &'static [(&'static str, &'static str, &'static str)] {
    if flag == Some("1") { &HOOKS } else { &[] }
}

pub static ON: AtomicBool = AtomicBool::new(false);
pub static COMMITTED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
pub static FAILED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// The original call threw: nothing committed (its exception goes on as stock).
pub static SKIPPED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

struct Ids {
    conn: FieldId,
    commit: MethodId,
}
// SAFETY: JNI member IDs are valid on any thread.
unsafe impl Send for Ids {}

static IDS: Mutex<Option<Ids>> = Mutex::new(None);

/// `this.conn.commit()`; exceptions are cleared and counted.
///
/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending; `this` a live
/// `ServerPlayerDB`.
pub unsafe fn commit(env: Env, this: JObject, site: usize) -> bool {
    let mut ids = IDS.lock().unwrap_or_else(|e| e.into_inner());
    unsafe {
        if ids.is_none() {
            let db = env.load_class(c"zombie.savefile.ServerPlayerDB");
            let conn = env.load_class(c"java.sql.Connection");
            if !db.is_null() && !conn.is_null() {
                let f = env.get_field_id(db, c"conn", c"Ljava/sql/Connection;");
                let m = env.get_method_id(conn, c"commit", c"()V");
                if !env.take_exception() && !f.is_null() && !m.is_null() {
                    *ids = Some(Ids { conn: f, commit: m });
                }
            }
            env.take_exception();
            for c in [db, conn] {
                if !c.is_null() {
                    env.delete_global_ref(c);
                }
            }
        }
        let ok = match ids.as_ref() {
            Some(i) if !this.is_null() => {
                let c = env.get_object_field(this, i.conn);
                if c.is_null() || env.take_exception() {
                    false
                } else {
                    env.call_void(c, i.commit, &[]);
                    let threw = env.take_exception();
                    env.delete_local_ref(c);
                    !threw
                }
            }
            _ => false,
        };
        let n = if ok { &COMMITTED[site] } else { &FAILED[site] };
        n.fetch_add(1, Ordering::Relaxed);
        ok
    }
}

pub fn report() -> String {
    let mut s = format!("playerdb_commit_on={}\n", ON.load(Ordering::Relaxed) as u8);
    for (i, name) in SITES.iter().enumerate() {
        s += &format!(
            "playerdb_commit_{name}_ok={}\nplayerdb_commit_{name}_failed={}\nplayerdb_commit_{name}_skipped={}\n",
            COMMITTED[i].load(Ordering::Relaxed),
            FAILED[i].load(Ordering::Relaxed),
            SKIPPED[i].load(Ordering::Relaxed)
        );
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Off unless the flag is exactly "1": then nothing is registered and the stock methods run
    /// untouched. On: exactly the four paths that leave a read open, with their 42.22.2
    /// descriptors. Controls: "true", "0" and an empty value are off too.
    #[test]
    fn off_registers_nothing_and_on_registers_the_four_paths() {
        for off in [None, Some(""), Some("0"), Some("true"), Some("yes")] {
            assert!(hooks(off).is_empty(), "{off:?}");
        }
        let on = hooks(Some("1"));
        assert_eq!(on.len(), 4);
        assert!(on.iter().all(|h| h.0 == "zombie/savefile/ServerPlayerDB"));
        assert_eq!(on[0], ("zombie/savefile/ServerPlayerDB", "create", "()V"));
        assert_eq!(on[1].1, "serverLoadNetworkCharacter");
        assert!(on[1].2.starts_with("(ILjava/lang/String;)") && on[1].2.ends_with("Lzombie/characters/IsoPlayer;"));
        assert_eq!((on[2].1, on[2].2), ("serverUpdateNetworkCharacterInt", "(Lzombie/savefile/ServerPlayerDB$NetworkCharacterData;)V"));
        assert_eq!((on[3].1, on[3].2), ("getNetworkUserSteamID", "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;"));
        assert_eq!(SITES, ["create", "load", "save", "steamid"]);
        assert_eq!(SITES.len(), HOOKS.len());
        let r = report();
        for name in SITES {
            assert!(r.contains(&format!("playerdb_commit_{name}_ok=0")), "{name}");
        }
        assert!(r.contains("playerdb_commit_on=0"));
    }
}
