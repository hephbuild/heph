//! What must hold for any two builds, old, new and unmerged.
//!
//! The cases are made from the world they come from: one line of merged
//! numbers, and builds cut from it at any point, some with numbers of their
//! own that never merged. Each side is asked with its own table, as it is in
//! life. The generator is seeded, so a failure names a case that comes back.

use super::tests::{feature, names};
use super::*;
use crate::link::Link;
use std::ffi::OsString;

/// SplitMix64: a few lines, and the same numbers on every machine.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Below `n`, which is not 0.
    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % n as u64).expect("fits")
    }

    /// True once in `n`.
    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn shuffle<T>(&mut self, list: &mut [T]) {
        for i in (1..list.len()).rev() {
            list.swap(i, self.below(i + 1));
        }
    }
}

/// Few names, so that two branches often take the same one.
const POOL: [&str; 12] = [
    "a", "a.a", "a.b", "a_b", "a1", "ab", "b", "b.a", "c", "d", "e", "f",
];
/// Names no table has.
const STRANGERS: [&str; 4] = ["x", "x.y", "a.z", "b1"];

#[derive(Debug, Clone)]
struct Number {
    digest: [u8; DIGEST_BYTES],
    features: Vec<Feature>,
}

/// The numbers a build was generated with, from 1.
#[derive(Debug, Clone)]
struct Tree(Vec<Number>);

impl Tree {
    /// Adds the next number, with up to three features new to this tree.
    fn grow(&mut self, rng: &mut Rng) {
        let mut features: Vec<Feature> = Vec::new();
        for _ in 0..rng.below(4) {
            let name = POOL[rng.below(POOL.len())];
            let mut taken = self.0.iter().flat_map(|n| &n.features).chain(&features);
            if taken.any(|f| f.name == name) {
                continue;
            }
            let side = [Side::Heph, Side::Plugin][rng.below(2)];
            features.push(Feature {
                class: Class::ALL[rng.below(Class::ALL.len())],
                fallback: Fallback::ALL[rng.below(Fallback::ALL.len())],
                ..feature(name, side, self.top() + 1)
            });
        }
        // No two numbers ever made have one digest, as if each covered its
        // whole past.
        let digest = rng.next().to_be_bytes();
        self.0.push(Number { digest, features });
    }

    fn top(&self) -> u32 {
        u32::try_from(self.0.len()).expect("small")
    }

    fn table(&self) -> Vec<&Feature> {
        self.0.iter().flat_map(|n| &n.features).collect()
    }

    fn digests(&self, min: u32, max: u32) -> Vec<u8> {
        let (from, to) = (min as usize - 1, max as usize);
        self.0[from..to].iter().flat_map(|n| n.digest).collect()
    }

    /// What a build of this tree says when nothing is held back.
    fn full(&self, side: Side) -> Hello {
        let has = self.table().into_iter().filter(|f| f.side == side);
        Hello {
            min: 1,
            max: self.top(),
            digests: self.digests(1, self.top()),
            provides: has.map(|f| f.name.to_owned()).collect(),
            ..Hello::default()
        }
    }

    /// What some build says: with features left out, names nobody knows, a
    /// raised minimum, a lowered maximum, and needs.
    fn hello(&self, side: Side, rng: &mut Rng) -> Hello {
        let mut hello = self.full(side);
        if rng.one_in(3) {
            hello.provides.retain(|_| !rng.one_in(3));
        }
        let mut odd = |list: &mut Vec<String>, from: &[&str], n: usize| {
            for _ in 0..rng.below(n) {
                let name = from[rng.below(from.len())].to_owned();
                if !list.contains(&name) {
                    list.push(name);
                }
            }
        };
        odd(&mut hello.provides, &STRANGERS, 3);
        odd(&mut hello.provides, &POOL, 2);
        // What a real build needs is a feature of the other side it knows.
        let known = self.table().into_iter().filter(|f| f.side != side);
        let known: Vec<&str> = known.map(|f| f.name).collect();
        if !known.is_empty() {
            odd(&mut hello.needs, &known, 3);
        }
        if rng.one_in(12) {
            hello.needs.push("x.needed".into());
        }
        if rng.one_in(4) {
            hello.max = 1 + u32::try_from(rng.below(self.0.len())).expect("small");
        }
        if rng.one_in(4) {
            hello.min = 1 + u32::try_from(rng.below(hello.max as usize)).expect("small");
        }
        hello.digests = self.digests(hello.min, hello.max);
        rng.shuffle(&mut hello.provides);
        rng.shuffle(&mut hello.needs);
        hello
    }
}

struct World {
    rng: Rng,
    heph: Tree,
    plugin: Tree,
}

impl World {
    fn new(seed: u64) -> Self {
        let mut rng = Rng(seed);
        let mut master = Tree(Vec::new());
        for _ in 0..1 + rng.below(6) {
            master.grow(&mut rng);
        }
        let build = |rng: &mut Rng| {
            let mut tree = master.clone();
            // At number 0 it shares nothing: another project's protocol.
            tree.0.truncate(if rng.one_in(20) {
                0
            } else {
                1 + rng.below(master.0.len())
            });
            let own = if rng.one_in(3) { rng.below(3) } else { 0 };
            for _ in 0..own.max(usize::from(tree.0.is_empty())) {
                tree.grow(rng);
            }
            tree
        };
        let (heph, plugin) = (build(&mut rng), build(&mut rng));
        World { rng, heph, plugin }
    }

    fn hellos(&mut self) -> (Hello, Hello) {
        (
            self.heph.hello(Side::Heph, &mut self.rng),
            self.plugin.hello(Side::Plugin, &mut self.rng),
        )
    }

    /// The numbers the two trees share, counted from 1.
    fn shared(&self) -> u32 {
        let pairs = self.heph.0.iter().zip(&self.plugin.0);
        let same = pairs.take_while(|(a, b)| a.digest == b.digest).count();
        u32::try_from(same).expect("small")
    }
}

const CASES: u64 = 20_000;

/// Every case, and a count of what the generator reached: a property that
/// only ever saw refusals would hold for nothing.
fn for_each_world(mut check: impl FnMut(u64, &mut World) -> bool) {
    let mut interesting = 0;
    for seed in 0..CASES {
        interesting += u64::from(check(seed, &mut World::new(seed)));
    }
    assert!(
        interesting > CASES / 10 && interesting < CASES,
        "{interesting} of {CASES} cases reached what this test is about"
    );
}

#[test]
fn both_sides_get_the_same_answer() {
    let mut rules = [0u32; 5];
    for_each_world(|seed, world| {
        let (heph, plugin) = world.hellos();
        let ours = agree(&heph, &plugin, &world.heph.table());
        let theirs = agree(&heph, &plugin, &world.plugin.table());
        assert_eq!(ours, theirs, "seed {seed}: {heph:?} {plugin:?}");
        if let Err(refusal) = &ours {
            rules[usize::from(refusal.rule())] += 1;
        }
        ours.is_ok()
    });
    assert!(rules[2] > 100 && rules[4] > 100, "{rules:?}");
}

/// Two builds meet at the last number they share, however far each went on,
/// and what is on is what both could name there.
#[test]
fn builds_meet_at_the_last_number_they_share() {
    for_each_world(|seed, world| {
        let (heph, plugin) = world.hellos();
        let shared = world.shared();
        let top = shared.min(heph.max).min(plugin.max);
        let reachable = top >= heph.min.max(plugin.min) && top > 0;
        let met = meet(&heph, &plugin, &world.heph.table());
        assert_eq!(met.is_ok(), reachable, "seed {seed}: {met:?}");
        let Ok(agreed) = met else { return false };
        assert_eq!(agreed.number(), top, "seed {seed}");
        for (side, tree, hello) in [
            (Side::Heph, &world.heph, &heph),
            (Side::Plugin, &world.plugin, &plugin),
        ] {
            for f in tree.table() {
                let listed = hello.provides.iter().any(|n| n == f.name);
                let expected = f.side == side && f.since <= top && listed;
                assert_eq!(agreed.is_on(side, f.name), expected, "seed {seed}: {f:?}");
            }
        }
        agreed.number() < world.heph.top().max(world.plugin.top())
    });
}

/// The order of a list, and the words for humans, reach no answer, refusals
/// included.
#[test]
fn order_and_words_do_not_matter() {
    for_each_world(|seed, world| {
        let (mut heph, mut plugin) = world.hellos();
        // Some malformed lists as well: which name is told must not depend on
        // their order either.
        if seed % 4 == 0 {
            plugin
                .provides
                .extend(names(&["Z", "", "Y", "a.", "a", "a"]));
            heph.needs.extend(names(&["b", "b", "a", "a"]));
        }
        let mut table = world.heph.table();
        let before = agree(&heph, &plugin, &table);
        for hello in [&mut heph, &mut plugin] {
            world.rng.shuffle(&mut hello.provides);
            world.rng.shuffle(&mut hello.needs);
            hello.software = format!("other {seed}");
            hello.refusal = "other".into();
        }
        world.rng.shuffle(&mut table);
        assert_eq!(before, agree(&heph, &plugin, &table), "seed {seed}");
        before.is_ok()
    });
}

/// A feature nobody else has heard of changes nothing at all.
#[test]
fn an_unknown_feature_changes_nothing() {
    for_each_world(|seed, world| {
        let (mut heph, mut plugin) = world.hellos();
        let table = world.heph.table();
        let before = agree(&heph, &plugin, &table);
        for hello in [&mut heph, &mut plugin] {
            hello.provides.push(format!("brand.new_{seed}"));
        }
        assert_eq!(before, agree(&heph, &plugin, &table), "seed {seed}");
        before.is_ok()
    });
}

/// Either side goes on to later numbers, merged ones or its own. A pair that
/// worked still works, at the same number or a higher one, and nothing that
/// was on goes off.
#[test]
fn a_later_number_never_breaks_a_pair() {
    for_each_world(|seed, world| {
        let (heph, plugin) = world.hellos();
        let Ok(before) = agree(&heph, &plugin, &world.heph.table()) else {
            return false;
        };
        let side = [Side::Heph, Side::Plugin][world.rng.below(2)];
        let old = match side {
            Side::Heph => &heph,
            Side::Plugin => &plugin,
        };
        // The next build of this side: the same tree, its own unmerged numbers
        // too, up to its top or beyond. It may hold back what it did before.
        let mut tree = match side {
            Side::Heph => world.heph.clone(),
            Side::Plugin => world.plugin.clone(),
        };
        for _ in 0..1 + world.rng.below(2) {
            tree.grow(&mut world.rng);
        }
        let mut next = tree.full(side);
        next.provides.retain(|n| {
            let had = old.provides.contains(n);
            had || !world.rng.one_in(3)
        });
        next.min = old.min;
        next.digests = tree.digests(next.min, next.max);
        next.needs.clone_from(&old.needs);
        let (heph, plugin) = match side {
            Side::Heph => (&next, &plugin),
            Side::Plugin => (&heph, &next),
        };
        let after = agree(heph, plugin, &tree.table());
        let after = after.unwrap_or_else(|e| panic!("seed {seed}: {e:?}"));
        assert!(after.number() >= before.number(), "seed {seed}");
        for side in [Side::Heph, Side::Plugin] {
            assert!(after.on(side).is_superset(before.on(side)), "seed {seed}");
        }
        true
    });
}

/// A plugin that was built goes on working with every heph that comes after,
/// as long as neither raises a minimum: what the whole protocol is for.
#[test]
fn a_built_plugin_works_with_every_later_heph() {
    for_each_world(|seed, world| {
        let mut master = Tree(Vec::new());
        for _ in 0..2 + world.rng.below(5) {
            master.grow(&mut world.rng);
        }
        let mut built = master.clone();
        built.0.truncate(1 + world.rng.below(master.0.len()));
        let mut plugin = built.full(Side::Plugin);
        // It may need anything its own number has of heph's.
        let known = built.table().into_iter().filter(|f| f.side == Side::Heph);
        plugin.needs = known.map(|f| f.name.to_owned()).collect();
        for top in built.top()..=master.top() {
            let mut later = master.clone();
            later.0.truncate(top as usize);
            let agreed = agree(&later.full(Side::Heph), &plugin, &later.table());
            let agreed = agreed.unwrap_or_else(|e| panic!("seed {seed} at {top}: {e:?}"));
            assert_eq!(agreed.number(), built.top(), "seed {seed}");
        }
        built.top() < master.top()
    });
}

/// Whatever is in a hello, the answer is an answer, and a swapped pair of
/// malformed hellos is as malformed.
#[test]
fn any_hello_gets_an_answer() {
    const EDGES: [u32; 6] = [0, 1, 2, 7, u32::MAX - 1, u32::MAX];
    const NAMES: [&str; 10] = ["", "a", "A", "a.", ".", "a\0", "é", "b", "\u{202e}", "a.b"];
    for_each_world(|seed, world| {
        let table = world.heph.table();
        let rng = &mut world.rng;
        let mut wild = || {
            let (min, max) = (EDGES[rng.below(6)], EDGES[rng.below(6)]);
            let exact = max.saturating_sub(min).saturating_add(1) as usize;
            let len = match rng.below(3) {
                0 => rng.below(80),
                _ if exact < 10 => exact * DIGEST_BYTES,
                _ => 8,
            };
            let mut list = || -> Vec<String> {
                let len = rng.below(3);
                let picked = (0..len).map(|_| NAMES[rng.below(NAMES.len())].to_owned());
                picked.collect()
            };
            Hello {
                min,
                max,
                provides: list(),
                needs: list(),
                digests: vec![9; len],
                ..Hello::default()
            }
        };
        let (a, b) = (wild(), wild());
        let answer = agree(&a, &b, &table);
        let bad = a.check().is_err() || b.check().is_err();
        let told = matches!(answer, Err(Refusal::Malformed { .. }));
        assert_eq!(told, bad, "seed {seed}: {a:?} {b:?}");
        let swapped = agree(&b, &a, &table);
        let bad_too = matches!(swapped, Err(Refusal::Malformed { .. }));
        assert_eq!(bad_too, bad, "seed {seed}: {a:?} {b:?}");
        bad
    });
}

/// The variables, set to anything heph starts with.
fn some_switches(full: &Hello, rng: &mut Rng) -> Switches {
    let max = full.min as usize + rng.below((full.max - full.min) as usize + 1);
    let max = rng.one_in(4).then(|| OsString::from(max.to_string()));
    let mut without = full.provides.clone();
    without.retain(|_| rng.one_in(3));
    let without = (rng.one_in(4) && !without.is_empty()).then(|| OsString::from(without.join(",")));
    Switches::parse(max.as_deref(), without.as_deref(), full).expect("good values")
}

/// A relay in between, one behind another too, and variables set: the two ends
/// still compute one answer, and what heph uses is what every host on the way
/// carries.
#[test]
fn a_relay_never_parts_the_two_ends_nor_adds_anything() {
    let (mut refused, mut stopped) = (0u32, 0u32);
    for_each_world(|seed, world| {
        let (full, guest) = world.hellos();
        let table = world.heph.table();
        let switches = some_switches(&full, &mut world.rng);
        let direct = Offer {
            full: &full,
            features: &table,
            switches: &switches,
            // One link in four has nothing but messages.
            over: match world.rng.one_in(4) {
                true => Over::new(Link::Pipe, |_, shares| shares.files),
                false => Over::ANYTHING,
            },
            relay: None,
        };
        // Relays are plugins too: other builds of the plugin's tree.
        let mut own: Option<Connection> = None;
        for _ in 0..1 + world.rng.below(2) {
            // They need nothing, so that most of them are there to relay.
            let mut hello = world.plugin.full(Side::Plugin);
            hello.provides.retain(|_| !world.rng.one_in(4));
            let mut carries: BTreeSet<String> = names(&POOL).into_iter().collect();
            carries.retain(|_| !world.rng.one_in(3));
            let relay = own.as_ref().map(|own| Relay {
                name: "outer.host",
                carries: &carries,
                own,
            });
            let next = Offer { relay, ..direct }.settle(&hello);
            let Ok(next) = next else { return false };
            own = Some(next);
        }
        let own = own.expect("at least one");
        let mut carries: BTreeSet<String> = names(&POOL).into_iter().collect();
        carries.retain(|_| !world.rng.one_in(3));
        carries.extend(names(&STRANGERS));
        let relay = Some(Relay {
            name: "inner.host",
            carries: &carries,
            own: &own,
        });
        let offer = Offer { relay, ..direct };

        let ours = offer.settle(&guest);
        let theirs = agree(&offer.hello(), &guest, &world.plugin.table());
        let straight = agree(&direct.hello(), &guest, &table);
        // It asks nothing new of a hello, and picks no number.
        let settled = |a: &Result<Agreed, Refusal>| a.as_ref().ok().map(Agreed::number);
        if let (Some(a), Some(b)) = (settled(&theirs), settled(&straight)) {
            assert_eq!(a, b, "seed {seed}");
        }
        let connection = match (&ours, &theirs) {
            (Ok(ours), Ok(_)) => ours,
            (Err(ours), Err(theirs)) => {
                assert_eq!(&ours.refusal, theirs, "seed {seed}");
                return false;
            }
            // heph alone knows that the guest's feature does not reach it.
            (Err(ours), Ok(_)) => {
                let Refusal::Unmet { of_heph, of_plugin } = &ours.refusal else {
                    panic!("seed {seed}: {ours:?}")
                };
                assert!(of_heph.is_empty() && !of_plugin.is_empty(), "seed {seed}");
                refused += 1;
                return false;
            }
            (Ok(_), Err(_)) => panic!("seed {seed}: heph goes on alone"),
        };
        let theirs = theirs.expect("agreed");
        assert_eq!(connection.agreed(), &theirs, "seed {seed}");
        let straight = straight.expect("a relay takes away, so it agrees without one");
        for f in &table {
            let through = match f.class {
                Class::Always | Class::Marker => true,
                Class::Kind => carries.contains(f.name),
                Class::Link | Class::RaisedLimit => {
                    carries.contains(f.name) && own.usable(f.side, f.name)
                }
            };
            let expected = straight.is_on(f.side, f.name) && through;
            let usable = connection.usable(f.side, f.name);
            assert_eq!(usable, expected, "seed {seed}: {f:?}");
            // Never both, never neither.
            let told = connection.off().get(&(f.side, f.name.to_owned()));
            assert_eq!(told.is_none(), usable, "seed {seed}: {f:?}");
            stopped += u32::from(straight.is_on(f.side, f.name) && !through);
        }
        true
    });
    assert!(refused > 100 && stopped > 1000, "{refused} {stopped}");
}
