//! A game that looks ahead: characters who play out many futures of the
//! world, compare them and choose the one that happens.
//!
//! The world is that of a text game (a MUD): rooms with exits, monsters,
//! characters. Its rules are SQL. Two characters look ahead:
//!
//! - A *seer* plays every turn open to it, 100 of them (five skills on
//!   twenty targets), each on a branch of the world, and takes the best.
//! - A *pet* walks 100 paths of 50 steps. All the futures are kept, so the
//!   same hundred answer three questions: which path earned the most
//!   experience, which cost the least blood, which brought the most gold.
//!
//! The branch that was chosen becomes the world, unless the world moved on
//! while the character was thinking. Then the same choice is played again,
//! with the same dice, on the world as it is now.
//!
//! The dice come from the program and not from SQLite's `random()`, one seed
//! for each future: that is what makes a future one that can be played again.
//! The best future is then also one of lucky rolls, and it happens as it was
//! seen. For a character that should not know its luck, play each choice under
//! several seeds, compare the averages, and play the chosen one under another.
//!
//! The world is made up. Where a game keeps its own in a file, two things are
//! the program's to do. What happened on a branch reaches that file only if
//! the program writes it there: nothing merges the two. And a file in WAL
//! mode, which a game that is running often has, is refused by
//! `Db::import_file`: import a copy made with `VACUUM INTO`.
//!
//! Run with `cargo run --release --example game`. It also times the two, on a
//! world of this size and on one sixteen times as large, against the plain
//! way to look ahead: one stock SQLite connection that plays a future, notes
//! its score and rolls it back.

use std::num::NonZero;
use std::time::Instant;

use forklite::rusqlite::{self, Connection};
use forklite::{Db, Error, Options, Snapshot};

const SEER: i64 = 1;
const PET: i64 = 2;
/// The room where the seer meets its twenty foes. No other monster is there.
const ARENA: i64 = 1;
const PATHS: u64 = 100;
const STEPS: usize = 50;

/// xorshift64: enough randomness for an example, and reproducible.
struct Dice(u64);

impl Dice {
    /// Seeds that are close together give rolls that are not.
    fn new(seed: u64) -> Dice {
        let mixed = (seed ^ 0x5EED).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        Dice((mixed ^ (mixed >> 29)) | 1)
    }

    /// From 1 to `sides`.
    fn roll(&mut self, sides: i64) -> i64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        1 + (self.0 % sides as u64) as i64
    }
}

/// How large a world is: a square of `side` by `side` rooms, and `monsters`
/// spread over it besides those of the arena.
#[derive(Clone, Copy)]
struct Size {
    side: i64,
    monsters: i64,
}

const WORLD: Size = Size { side: 200, monsters: 20_000 };
const LARGE: Size = Size { side: 800, monsters: 320_000 };
const MIB: f64 = 1024.0 * 1024.0;

/// Writes the world into an empty database, of forklite or of stock SQLite.
fn build(conn: &Connection, size: Size) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE room(id INTEGER PRIMARY KEY, name TEXT NOT NULL);
         CREATE TABLE exit(
             room INTEGER NOT NULL, dest INTEGER NOT NULL,
             PRIMARY KEY (room, dest)) WITHOUT ROWID;
         CREATE TABLE monster(
             id INTEGER PRIMARY KEY, room INTEGER NOT NULL,
             hp INTEGER NOT NULL, attack INTEGER NOT NULL,
             exp INTEGER NOT NULL, gold INTEGER NOT NULL);
         CREATE INDEX monster_room ON monster(room);
         CREATE TABLE character(
             id INTEGER PRIMARY KEY, name TEXT NOT NULL, room INTEGER NOT NULL,
             hp INTEGER NOT NULL, max_hp INTEGER NOT NULL, mana INTEGER NOT NULL,
             exp INTEGER NOT NULL DEFAULT 0, gold INTEGER NOT NULL DEFAULT 0);
         -- `reach`: how many foes it hits. `guard`: percent of the answer it stops.
         CREATE TABLE skill(
             id INTEGER PRIMARY KEY, name TEXT NOT NULL, mana INTEGER NOT NULL,
             power INTEGER NOT NULL, reach INTEGER NOT NULL,
             heal INTEGER NOT NULL, guard INTEGER NOT NULL);
         INSERT INTO skill(name, mana, power, reach, heal, guard) VALUES
             ('strike', 0, 12, 1, 0, 0), ('firebolt', 6, 26, 1, 0, 0),
             ('cleave', 8, 12, 3, 0, 0), ('drain', 9, 14, 1, 14, 0),
             ('ward', 5, 8, 1, 0, 50);",
    )?;
    let Size { side, monsters } = size;
    let mut room = conn.prepare("INSERT INTO room VALUES (?1, ?2)")?;
    let mut exit = conn.prepare("INSERT INTO exit VALUES (?1, ?2)")?;
    for y in 0..side {
        for x in 0..side {
            let id = 1 + y * side + x;
            room.execute((id, format!("room {x} east, {y} south")))?;
            let near = [(x - 1, y), (x + 1, y), (x, y - 1), (x, y + 1)];
            for (x, y) in near {
                if (0..side).contains(&x) && (0..side).contains(&y) {
                    exit.execute((id, 1 + y * side + x))?;
                }
            }
        }
    }
    let mut dice = Dice::new(0);
    let mut monster =
        conn.prepare("INSERT INTO monster(room, hp, attack, exp, gold) VALUES (?1,?2,?3,?4,?5)")?;
    for n in 0..20 + monsters {
        let room = if n < 20 { ARENA } else { ARENA + dice.roll(side * side - 1) };
        monster.execute((
            room,
            5 + dice.roll(25),
            dice.roll(4),
            4 + dice.roll(12),
            dice.roll(20),
        ))?;
    }
    conn.execute(
        "INSERT INTO character(id, name, room, hp, max_hp, mana)
         VALUES (?1, 'seer', ?2, 120, 150, 40), (?3, 'pet', ?4, 200, 200, 0)",
        (SEER, ARENA, PET, side * side / 2 + side / 2),
    )?;
    Ok(())
}

fn position(conn: &Connection, who: i64) -> rusqlite::Result<i64> {
    conn.prepare_cached("SELECT room FROM character WHERE id = ?1")?
        .query_row([who], |row| row.get(0))
}

/// Gives a character what the dead of its room were worth and takes them away.
fn loot(conn: &Connection, who: i64, room: i64) -> rusqlite::Result<()> {
    let (exp, gold): (i64, i64) = conn
        .prepare_cached(
            "SELECT coalesce(sum(exp), 0), coalesce(sum(gold), 0)
             FROM monster WHERE room = ?1 AND hp <= 0",
        )?
        .query_row([room], |row| Ok((row.get(0)?, row.get(1)?)))?;
    // Every monster is worth something, so nothing to take means none died.
    if exp > 0 {
        conn.prepare_cached("DELETE FROM monster WHERE room = ?1 AND hp <= 0")?.execute([room])?;
        conn.prepare_cached("UPDATE character SET exp = exp + ?2, gold = gold + ?3 WHERE id = ?1")?
            .execute([who, exp, gold])?;
    }
    Ok(())
}

/// One turn the seer could take.
#[derive(Clone, Debug, PartialEq)]
struct Turn {
    skill: i64,
    name: String,
    target: i64,
    seed: u64,
}

/// Every turn open to the seer: each skill it has the mana for, on each foe
/// in the room.
fn turns(conn: &Connection, round: u64) -> rusqlite::Result<Vec<Turn>> {
    conn.prepare(
        "SELECT skill.id, skill.name, monster.id
         FROM character JOIN skill ON skill.mana <= character.mana
              JOIN monster ON monster.room = character.room
         WHERE character.id = ?1 ORDER BY skill.id, monster.id",
    )?
    .query_map([SEER], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
    .zip((round << 32)..)
    .map(|(row, seed)| row.map(|(skill, name, target)| Turn { skill, name, target, seed }))
    .collect()
}

/// Plays one turn: the skill, the loot, the answer of whoever still stands.
/// Returns what the world is then worth to the seer.
///
/// The turn may be played on a world that is not the one it was chosen in.
/// A seer without the mana, or dead by then, does nothing. Without its target
/// the skill hits the next foe after it, or nobody if there is none.
fn play(conn: &Connection, turn: &Turn) -> rusqlite::Result<i64> {
    let mut dice = Dice::new(turn.seed);
    let room = position(conn, SEER)?;
    let (cost, power, reach, heal, guard): (i64, i64, i64, i64, i64) = conn
        .prepare_cached("SELECT mana, power, reach, heal, guard FROM skill WHERE id = ?1")?
        .query_row([turn.skill], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
        })?;
    let cast = conn
        .prepare_cached(
            "UPDATE character SET mana = mana - ?2, hp = min(max_hp, hp + ?3)
             WHERE id = ?1 AND mana >= ?2 AND hp > 0",
        )?
        .execute([SEER, cost, heal])?;
    if cast == 1 {
        // Found first and then wounded one by one. With `WHERE id IN (SELECT ..)`
        // SQLite builds a temporary table on each call, and a turn is slower.
        let hit: Vec<i64> = conn
            .prepare_cached(
                "SELECT id FROM monster WHERE room = ?1 AND id >= ?2 ORDER BY id LIMIT ?3",
            )?
            .query_map([room, turn.target, reach], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        let damage = power + dice.roll(8);
        let mut wound = conn.prepare_cached("UPDATE monster SET hp = hp - ?2 WHERE id = ?1")?;
        for id in hit {
            wound.execute([id, damage])?;
        }
        loot(conn, SEER, room)?;
    }
    let guard = if cast == 1 { guard } else { 0 };
    conn.prepare_cached(
        "UPDATE character SET hp = max(0, hp - (100 - ?3) * (?4 +
             (SELECT coalesce(sum(attack), 0) FROM monster WHERE room = ?2)) / 100)
         WHERE id = ?1",
    )?
    .execute([SEER, room, guard, dice.roll(10)])?;
    // What the seer cares for is a query. A turn that kills it is the worst.
    conn.prepare_cached(
        "SELECT CASE WHEN hp = 0 THEN -1000000 ELSE 3 * exp + gold + 2 * hp + mana END
         FROM character WHERE id = ?1",
    )?
    .query_row([SEER], |row| row.get(0))
}

/// What one path brought the pet.
#[derive(Clone, Debug, PartialEq)]
struct Walk {
    exp: i64,
    gold: i64,
    damage: i64,
    alive: bool,
    /// The rooms it went through, in order, the first one included.
    rooms: Vec<i64>,
}

/// Walks one path. On each step the pet trades blows with a monster of the
/// room, or, one time in four and when there is none, moves on.
fn walk(conn: &Connection, seed: &u64) -> rusqlite::Result<Walk> {
    let purse = |conn: &Connection| -> rusqlite::Result<(i64, i64, i64)> {
        conn.prepare_cached("SELECT exp, gold, hp FROM character WHERE id = ?1")?
            .query_row([PET], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
    };
    let mut dice = Dice::new(*seed);
    let (exp, gold, mut hp) = purse(conn)?;
    let start = hp;
    let mut room = position(conn, PET)?;
    let mut rooms = vec![room];
    let mut foe = conn
        .prepare_cached("SELECT id, hp, attack FROM monster WHERE room = ?1 ORDER BY id LIMIT 1")?;
    let mut exits = conn.prepare_cached("SELECT dest FROM exit WHERE room = ?1 ORDER BY dest")?;
    for _ in 0..STEPS {
        if hp == 0 {
            break;
        }
        let mut found = foe.query([room])?;
        let here: Option<(i64, i64, i64)> = match found.next()? {
            Some(row) => Some((row.get(0)?, row.get(1)?, row.get(2)?)),
            None => None,
        };
        drop(found);
        match here {
            Some((id, foe_hp, attack)) if dice.roll(4) > 1 => {
                let left = foe_hp - 4 - dice.roll(8);
                conn.prepare_cached("UPDATE monster SET hp = ?2 WHERE id = ?1")?
                    .execute([id, left])?;
                if left <= 0 {
                    loot(conn, PET, room)?;
                } else {
                    hp = (hp - attack - dice.roll(4)).max(0);
                    conn.prepare_cached("UPDATE character SET hp = ?2 WHERE id = ?1")?
                        .execute([PET, hp])?;
                }
            }
            _ => {
                let open: Vec<i64> =
                    exits.query_map([room], |row| row.get(0))?.collect::<Result<_, _>>()?;
                // Every room of this world has an exit.
                room = open[dice.roll(open.len() as i64) as usize - 1];
                conn.prepare_cached("UPDATE character SET room = ?2 WHERE id = ?1")?
                    .execute([PET, room])?;
                rooms.push(room);
            }
        }
    }
    let after = purse(conn)?;
    Ok(Walk {
        exp: after.0 - exp,
        gold: after.1 - gold,
        damage: start - after.2,
        alive: after.2 > 0,
        rooms,
    })
}

/// What the owner of the pet asked it for.
#[derive(Clone, Copy, Debug)]
enum Goal {
    Experience,
    Safety,
    Gold,
}

/// A future: what it brought, and the world as it left it.
type Future<T> = (T, Snapshot);

/// The best path for a goal, of those the pet comes back from.
fn choose(futures: &[Future<Walk>], goal: Goal) -> Option<usize> {
    let key = |walk: &Walk| match goal {
        Goal::Experience => (walk.exp, -walk.damage),
        Goal::Safety => (-walk.damage, walk.exp),
        Goal::Gold => (walk.gold, -walk.damage),
    };
    (0..futures.len()).filter(|&n| futures[n].0.alive).max_by_key(|&n| key(&futures[n].0))
}

/// Plays every plan on a branch of its own from one world, the plans shared
/// out among `threads`. The futures come back in the order of the plans.
fn look_ahead<P: Sync, T: Send>(
    world: &Snapshot,
    plans: &[P],
    threads: usize,
    rules: impl Fn(&Connection, &P) -> rusqlite::Result<T> + Sync,
) -> Result<Vec<Future<T>>, Error> {
    let play = |plans: &[P]| -> Result<Vec<Future<T>>, Error> {
        // A whole future is one `apply`: a branch, one transaction, one snapshot.
        plans.iter().map(|plan| world.apply(|tx| rules(tx, plan))).collect()
    };
    if threads <= 1 || plans.is_empty() {
        return play(plans);
    }
    let shares: Vec<_> = std::thread::scope(|scope| {
        let play = &play;
        let running: Vec<_> = plans
            .chunks(plans.len().div_ceil(threads))
            .map(|share| scope.spawn(move || play(share)))
            .collect();
        running.into_iter().map(|thread| thread.join().expect("a thread looks ahead")).collect()
    });
    let mut futures = Vec::with_capacity(plans.len());
    for share in shares {
        futures.extend(share?);
    }
    Ok(futures)
}

/// The plain way: play a future on the only copy there is, keep what it
/// brought and roll it back.
fn look_ahead_by_rollback<P, T>(
    conn: &mut Connection,
    plans: &[P],
    rules: impl Fn(&Connection, &P) -> rusqlite::Result<T>,
) -> rusqlite::Result<Vec<T>> {
    let mut outcomes = Vec::with_capacity(plans.len());
    for plan in plans {
        let tx = conn.transaction()?;
        outcomes.push(rules(&tx, plan)?);
        tx.rollback()?;
    }
    Ok(outcomes)
}

#[derive(Debug, PartialEq)]
enum Settled {
    /// The future that was seen is the world now.
    AsSeen,
    /// The world had moved, and the choice was played again on it.
    PlayedAgain,
}

/// Makes the chosen future happen. `seen` is the world the character looked
/// ahead from, and `again` plays the choice.
///
/// Branches are not merged. If the world is no longer `seen`, promoting the
/// future would undo what others did since, so `again` runs on the new one,
/// where the choice may turn out otherwise than it was seen: it may no longer
/// be the best, and the character may even die of it. A game that minds looks
/// ahead again instead.
///
/// It tries until it wins, which is as long as others keep changing the world
/// faster than `again` runs. A server with a tick to keep would give up after
/// a few times.
fn settle(
    db: &Db,
    seen: &Snapshot,
    future: &Snapshot,
    again: impl Fn(&Connection) -> rusqlite::Result<()>,
) -> Result<Settled, Error> {
    let Err(moved) = db.compare_and_promote(seen, future) else {
        return Ok(Settled::AsSeen);
    };
    let mut now = moved.current;
    loop {
        let ((), next) = now.apply(|tx| again(tx))?;
        match db.compare_and_promote(&now, &next) {
            Ok(()) => return Ok(Settled::PlayedAgain),
            Err(moved) => now = moved.current,
        }
    }
}

/// The middle of `rounds` timings, in milliseconds.
fn median_ms(rounds: usize, mut run: impl FnMut() -> Result<(), Error>) -> Result<f64, Error> {
    let mut times = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let started = Instant::now();
        run()?;
        times.push(started.elapsed().as_secs_f64() * 1e3);
    }
    times.sort_by(f64::total_cmp);
    Ok(times[rounds / 2])
}

/// Times the same plans under the same rules in the ways there are, and
/// counts the pages the futures hold beside those of the world.
fn compare<P: Sync, T: Send>(
    db: &Db,
    stock: &mut Connection,
    what: &str,
    plans: &[P],
    rules: impl Fn(&Connection, &P) -> rusqlite::Result<T> + Sync,
) -> Result<(), Error> {
    const ROUNDS: usize = 21;
    let world = &db.head();
    let threads = std::thread::available_parallelism().map_or(1, NonZero::get);
    let before = db.stats().live_pages;
    let futures = look_ahead(world, plans, 1, &rules)?;
    let held = (db.stats().live_pages - before) as f64 * 4096.0 / MIB;
    drop(futures);
    // Each time includes dropping the futures.
    let one = median_ms(ROUNDS, || look_ahead(world, plans, 1, &rules).map(drop))?;
    let all = median_ms(ROUNDS, || look_ahead(world, plans, threads, &rules).map(drop))?;
    let rollback =
        median_ms(ROUNDS, || Ok(look_ahead_by_rollback(stock, plans, &rules).map(drop)?))?;
    println!("  {what:<22}{one:>9.2} ms{all:>9.2} ms{rollback:>9.2} ms{held:>9.1} MiB");
    Ok(())
}

/// Both characters on a world of one size.
fn measure(size: Size) -> Result<(), Error> {
    let db = Db::new(Options::default())?;
    let ((), world) = db.head().apply(|tx| build(tx, size))?;
    db.promote(&world);
    let mut stock = Connection::open_in_memory()?;
    let tx = stock.transaction()?;
    build(&tx, size)?;
    tx.commit()?;
    println!("a world of {:.1} MiB", world.page_count() as f64 * 4096.0 / MIB);
    let options = world.read(|conn| turns(conn, 1))?;
    compare(&db, &mut stock, "100 turns", &options, play)?;
    let seeds: Vec<u64> = (0..PATHS).collect();
    compare(&db, &mut stock, "100 paths of 50 steps", &seeds, walk)
}

fn main() -> Result<(), Error> {
    let db = Db::new(Options::default())?;
    let ((), start) = db.head().apply(|tx| build(tx, WORLD))?;
    db.promote(&start);
    println!(
        "the world: {} rooms, {} monsters, {:.1} MiB\n",
        WORLD.side * WORLD.side,
        WORLD.monsters + 20,
        start.page_count() as f64 * 4096.0 / MIB
    );

    // The seer sees every turn it could take, and the best one happens.
    let world = db.head();
    let options = world.read(|conn| turns(conn, 1))?;
    let futures = look_ahead(&world, &options, 1, play)?;
    let best = (0..futures.len()).max_by_key(|&n| futures[n].0).expect("a turn to take");
    let worst = futures.iter().map(|future| future.0).min().expect("a turn to take");
    let turn = &options[best];
    let settled = settle(&db, &world, &futures[best].1, |conn| play(conn, turn).map(drop))?;
    println!(
        "the seer saw {} turns, worth {worst} to {}, and took {} on monster {} ({settled:?})",
        futures.len(),
        futures[best].0,
        turn.name,
        turn.target
    );
    drop(futures);

    // The pet walks a hundred paths, and the same futures answer each goal.
    let world = db.head();
    // The next time it thinks, a game gives it other seeds, as the seer has.
    let seeds: Vec<u64> = (0..PATHS).collect();
    let before = db.stats().live_pages;
    let futures = look_ahead(&world, &seeds, 1, walk)?;
    let held = (db.stats().live_pages - before) as f64 * 4096.0 / MIB;
    println!("\nthe pet saw {PATHS} paths of {STEPS} steps; the futures hold {held:.1} MiB:");
    for goal in [Goal::Experience, Goal::Safety, Goal::Gold] {
        let Some(n) = choose(&futures, goal) else { continue };
        let (Walk { exp, gold, damage, rooms, .. }, future) = &futures[n];
        // A future is a database. Ask it anything, as here for where the pet is.
        let place: String = future.read(|conn| {
            conn.query_row(
                "SELECT room.name FROM character JOIN room ON room.id = character.room
                 WHERE character.id = ?1",
                [PET],
                |row| row.get(0),
            )
        })?;
        println!(
            "  {:<11} path {n:>2}: {exp:>3} exp, {gold:>3} gold, {damage:>2} damage, {:>2} moves, ends in {place}",
            format!("{goal:?}"),
            rooms.len() - 1
        );
    }

    // While the pet was thinking, the seer drank a potion.
    let ((), later) = world.apply(|tx| {
        tx.execute("UPDATE character SET mana = mana + 5 WHERE id = ?1", [SEER]).map(drop)
    })?;
    db.compare_and_promote(&world, &later).expect("nobody else writes here");
    if let Some(n) = choose(&futures, Goal::Gold) {
        let settled = settle(&db, &world, &futures[n].1, |conn| walk(conn, &seeds[n]).map(drop))?;
        println!("it took the path for gold ({settled:?}: the world had moved)");
    }
    drop(futures);

    let threads = std::thread::available_parallelism().map_or(1, NonZero::get);
    println!(
        "\n{:<24}{:>12}{:>12}{:>12}{:>13}",
        "median of 21 rounds",
        "1 thread",
        format!("{threads} threads"),
        "rollback",
        "futures hold"
    );
    measure(WORLD)?;
    measure(LARGE)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SMALL: Size = Size { side: 30, monsters: 600 };

    fn small() -> (Db, Snapshot) {
        let db = Db::new(Options::default()).unwrap();
        let ((), start) = db.head().apply(|tx| build(tx, SMALL)).unwrap();
        db.promote(&start);
        (db, start)
    }

    fn stock() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        build(&conn, SMALL).unwrap();
        conn
    }

    /// Every row the rules can change, as text.
    fn dump(conn: &Connection) -> rusqlite::Result<String> {
        conn.query_row(
            "SELECT (SELECT group_concat(concat_ws(',', id, room, hp, mana, exp, gold), ';')
                     FROM (SELECT * FROM character ORDER BY id))
                 || '|' ||
                    (SELECT group_concat(concat_ws(',', id, room, hp), ';')
                     FROM (SELECT * FROM monster ORDER BY id))",
            [],
            |row| row.get(0),
        )
    }

    /// Holds every future to one played on stock SQLite, in what it brought
    /// and in the world it left.
    fn agrees_with_stock<P: Sync, T: Send + PartialEq + std::fmt::Debug>(
        plans: &[P],
        rules: impl Fn(&Connection, &P) -> rusqlite::Result<T> + Sync,
    ) {
        let (db, start) = small();
        let untouched = start.read(dump).unwrap();
        let mut stock = stock();
        assert_eq!(dump(&stock).unwrap(), untouched);
        let expected = look_ahead_by_rollback(&mut stock, plans, |conn, plan| {
            Ok((rules(conn, plan)?, dump(conn)?))
        })
        .unwrap();
        for threads in [1, 3, 8] {
            let futures = look_ahead(&start, plans, threads, &rules).unwrap();
            assert_eq!(futures.len(), plans.len());
            // Read after all were made, so that each had the chance to be
            // written over by another.
            for ((outcome, future), (wanted, world)) in futures.iter().zip(&expected) {
                assert_eq!(outcome, wanted);
                assert_eq!(&future.read(dump).unwrap(), world);
            }
        }
        assert_eq!(db.head().read(dump).unwrap(), untouched);
    }

    #[test]
    fn every_turn_ends_as_it_does_on_stock_sqlite() {
        let options = turns(&stock(), 1).unwrap();
        assert_eq!(options.len(), 100);
        agrees_with_stock(&options, play);
    }

    #[test]
    fn every_path_ends_as_it_does_on_stock_sqlite() {
        let seeds: Vec<u64> = (0..PATHS).collect();
        agrees_with_stock(&seeds, walk);
    }

    #[test]
    fn the_future_that_was_seen_becomes_the_world() {
        let (db, start) = small();
        let options = start.read(|conn| turns(conn, 1)).unwrap();
        let futures = look_ahead(&start, &options, 1, play).unwrap();
        let seen = futures[7].1.read(dump).unwrap();
        let settled = settle(&db, &start, &futures[7].1, |_| panic!("nothing moved")).unwrap();
        assert_eq!(settled, Settled::AsSeen);
        assert_eq!(db.head().read(dump).unwrap(), seen);
    }

    /// On a world that moved the seer may be dead, or its target gone.
    #[test]
    fn a_turn_played_too_late_does_no_harm() {
        let (_db, start) = small();
        let options = start.read(|conn| turns(conn, 1)).unwrap();
        let drain = options.iter().find(|turn| turn.name == "drain").unwrap();
        let state = "SELECT hp, mana, (SELECT sum(hp) FROM monster) FROM character WHERE id = 1";
        let after = |change: &str, turn: &Turn| -> (i64, i64, i64) {
            start
                .read(|conn| {
                    conn.execute_batch(change)?;
                    play(conn, turn)?;
                    conn.query_row(state, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                })
                .unwrap()
        };
        let foes = |change: &str| -> i64 {
            start
                .read(|conn| {
                    conn.execute_batch(change)?;
                    conn.query_row("SELECT sum(hp) FROM monster", [], |r| r.get(0))
                })
                .unwrap()
        };
        let died = "UPDATE character SET hp = 0 WHERE id = 1";
        assert_eq!(after(died, drain), (0, 40, foes(died)), "the dead stay dead");
        let gone = "DELETE FROM monster WHERE id = 20";
        let last = options.iter().find(|turn| turn.target == 20).unwrap();
        assert_eq!(after(gone, last).2, foes(gone), "nobody else is hit");
    }

    /// The pet looked ahead, and then somebody else changed the world. Both
    /// changes have to be in it afterwards.
    #[test]
    fn a_world_that_moved_keeps_what_moved_it() {
        let (db, start) = small();
        let seeds: Vec<u64> = (0..PATHS).collect();
        let futures = look_ahead(&start, &seeds, 1, walk).unwrap();
        let n = choose(&futures, Goal::Experience).unwrap();

        let potion = "UPDATE character SET mana = mana + 5 WHERE name = 'seer'";
        let (_, later) = db.head().apply(|tx| tx.execute(potion, [])).unwrap();
        db.promote(&later);
        let settled =
            settle(&db, &start, &futures[n].1, |conn| walk(conn, &seeds[n]).map(drop)).unwrap();
        assert_eq!(settled, Settled::PlayedAgain);

        let mut wanted = stock();
        let tx = wanted.transaction().unwrap();
        walk(&tx, &seeds[n]).unwrap();
        tx.execute(potion, []).unwrap();
        assert_eq!(db.head().read(dump).unwrap(), dump(&tx).unwrap());
    }

    /// A second change that lands while the choice is played again sends it
    /// round once more.
    #[test]
    fn a_world_that_keeps_moving_loses_nothing() {
        let (db, start) = small();
        let options = start.read(|conn| turns(conn, 1)).unwrap();
        let futures = look_ahead(&start, &options, 1, play).unwrap();
        let step_aside = || {
            let sql = "UPDATE character SET gold = gold + 1 WHERE name = 'pet'";
            let (_, next) = db.head().apply(|tx| tx.execute(sql, [])).unwrap();
            db.promote(&next);
        };
        step_aside();
        let played = std::cell::Cell::new(0);
        settle(&db, &start, &futures[0].1, |conn| {
            played.set(played.get() + 1);
            if played.get() < 3 {
                step_aside();
            }
            play(conn, &options[0]).map(drop)
        })
        .unwrap();
        assert_eq!(played.get(), 3);
        let (gold, foes): (i64, i64) = db
            .head()
            .read(|conn| {
                let gold = "SELECT gold FROM character WHERE name = 'pet'";
                let hurt = "SELECT sum(hp) FROM monster WHERE room = 1";
                Ok((
                    conn.query_row(gold, [], |r| r.get(0))?,
                    conn.query_row(hurt, [], |r| r.get(0))?,
                ))
            })
            .unwrap();
        assert_eq!(gold, 3);
        let once = futures[0]
            .1
            .read(|conn| {
                conn.query_row("SELECT sum(hp) FROM monster WHERE room = 1", [], |r| r.get(0))
            })
            .unwrap();
        assert_eq!(foes, once, "the turn counts once");
    }

    #[test]
    fn each_goal_gets_the_best_path_the_pet_survives() {
        let (_db, start) = small();
        let walk = |exp, gold, damage, alive| {
            (Walk { exp, gold, damage, alive, rooms: vec![1] }, start.clone())
        };
        let futures = [
            walk(90, 90, 200, false),
            walk(50, 10, 40, true),
            walk(20, 60, 30, true),
            walk(10, 5, 2, true),
        ];
        assert_eq!(choose(&futures, Goal::Experience), Some(1));
        assert_eq!(choose(&futures, Goal::Gold), Some(2));
        assert_eq!(choose(&futures, Goal::Safety), Some(3));
        assert_eq!(choose(&futures[..1], Goal::Safety), None);
    }
}
