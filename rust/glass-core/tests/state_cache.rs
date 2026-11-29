use liquid_glass_core::{
    cache::{
        AnimationRuntime, CacheArena, INITIAL_SEED, MAX_CACHE_ENTRIES, ModelIdSpec, ModelKey,
        ResolvedIDs, ResolvedPhase, SeedValues,
    },
    frame::Frame,
    matching::{GlassContainer, GlassEntry},
    material::{
        BackgroundStyle,
        adaptive::{BackdropTable, DEFAULT_BACKDROP_CAPACITY, Profile as AdaptiveProfile},
        recipe::{RecipeRole, SdrRecipe},
        spec::Dimensions,
    },
    overlay::Appearance,
    raster::{PixelRect, Scale, Viewport},
    shape::Rectangle,
};

fn solid_frame(w: u32, h: u32, rgba: [f32; 4]) -> Frame {
    let vp = Viewport::new(w, h, Scale::One).unwrap();
    let count = (w as usize) * (h as usize);
    Frame::new(vp, vec![rgba; count]).unwrap()
}

fn rrect(origin: [f64; 2], size: [f64; 2], radius: f64) -> Rectangle {
    Rectangle {
        origin,
        size,
        radii: [radius; 4],
        continuous: true,
    }
}

#[test]
fn seed_values_matches_26a434_initial_sentinel_wraparound_and_cow_collect() {
    // `GlassContainerCache.init` (`0x1909e5070`): `mov w24, #-1` -> `0xffff_ffff`,
    // wrapping cleanly to `0` on the first `advance_seed()` (`add w8, w8, #1`).
    let mut sv: SeedValues<u64, String> = SeedValues::new();
    assert_eq!(sv.seed(), INITIAL_SEED);
    assert_eq!(sv.capacity(), MAX_CACHE_ENTRIES);
    assert!(sv.is_uniquely_referenced());
    assert_eq!(sv.advance_seed(), 0);

    // Exact boundary wraparound parity (`0`, `17`, `0xffff_ffff`) for `SeedValues.collect`
    // (`0x224eafea4` / `0x224eb00e4`).
    for current_seed in [0_u32, 17_u32, u32::MAX] {
        let mut table: SeedValues<u64, u32> = SeedValues::new();
        let prev_seed = current_seed.wrapping_sub(1);
        table.set_seed(prev_seed);
        table.set_value(99, Some(990)).unwrap();
        table.set_seed(current_seed);
        table.set_value(98, Some(980)).unwrap();

        // Non-refreshing `peek` leaves key 99 at `prev_seed`.
        assert_eq!(table.peek(&99), Some(&990));
        assert_eq!(table.peek_seed(&99), Some(prev_seed));
        assert_eq!(table.peek_seed(&98), Some(current_seed));

        let swept = table.collect();
        assert_eq!(swept, 1);
        assert_eq!(table.len(), 1);
        assert_eq!(table.peek(&98), Some(&980));
        assert_eq!(table.peek(&99), None);
        assert_eq!(table.cow_copies(), 0, "unique owner must mutate in-place without COW");

        // Second `collect()` with no stale entries performs zero work and zero COW even when shared.
        let shared = table.clone();
        assert!(!table.is_uniquely_referenced());
        assert_eq!(table.collect(), 0);
        assert_eq!(table.cow_copies(), 0);
        drop(shared);
    }

    // Touch-on-lookup (`0x2249939c8`) refreshes seed and isolates shared clones via COW.
    sv.set_value(1, Some("alpha".into())).unwrap();
    sv.set_value(2, Some("beta".into())).unwrap();
    let parent_snapshot = sv.clone();
    assert!(!sv.is_uniquely_referenced());

    assert_eq!(sv.advance_seed(), 1);
    assert_eq!(sv.get_and_touch(&1).map(String::as_str), Some("alpha"));
    assert_eq!(sv.cow_copies(), 1, "first write on shared storage triggers exactly 1 COW clone");
    // Subsequent mutations on the now-unique storage must NOT re-copy.
    assert_eq!(sv.collect(), 1, "key 2 stayed at seed 0 and is swept");
    assert_eq!(sv.cow_copies(), 1);
    assert_eq!(sv.len(), 1);
    // Parent snapshot remains completely untouched!
    assert_eq!(parent_snapshot.len(), 2);
    assert_eq!(parent_snapshot.peek(&2).map(String::as_str), Some("beta"));

    // Hard 256-entry capacity bound (`C04`): 257th distinct key fails without mutating existing state.
    let mut bounded: SeedValues<u64, u64> = SeedValues::new();
    bounded.advance_seed();
    for k in 0..(MAX_CACHE_ENTRIES as u64) {
        bounded.set_value(k, Some(k * 10)).unwrap();
    }
    let frozen = bounded.clone();
    assert!(bounded.set_value(999, Some(1)).is_err());
    assert!(bounded.get_or_insert_with(1000, || Ok(2)).is_err());
    assert_eq!(bounded.cow_copies(), 0, "rejected capacity checks must not clone shared storage");
    assert_eq!(bounded.len(), MAX_CACHE_ENTRIES);
    drop(frozen);
}

#[test]
fn resolved_ids_matches_26a434_unicorn_oracle_and_alias_migration() {
    // Exact port of `check_native_glass_resolved_ids.py` against `26A434` machine semantics:
    // `currentID` (`0x22453c4f4`), `existingID` (`0x22453e000`), `updateID` (`0x22453e168`),
    // `migrateID` (`0x22453c6e8`), `modelEntries` (`0x22452ca74`), and `collect` (`0x224eb032c`).
    let mut r = ResolvedIDs::new();
    assert_eq!(r.generation(), 0xffff_ffff);
    assert_eq!(r.pending_next_id(), 0);
    assert_eq!(r.current_id(100, &[10, 11]), None);

    r.update_id(100, &[10, 11], Some(44)).unwrap();
    r.update_id(200, &[20, 21], Some(55)).unwrap();
    // Ordered alias precedence when primary `300` is absent.
    assert_eq!(r.current_id(300, &[11, 20]), Some(44));
    assert_eq!(r.current_id(300, &[20, 11]), Some(55));

    // Explicit primary wins over changed aliases.
    r.update_id(300, &[11, 20], Some(66)).unwrap();
    assert_eq!(r.current_id(300, &[11, 20]), Some(66));
    assert_eq!(r.current_id(100, &[10, 11]), Some(44));

    // `migrate_id` removes source primary + all source aliases and binds target primary + aliases.
    assert_eq!(r.migrate_id(100, &[10, 11], 200, &[20, 21]).unwrap(), Some(44));
    assert_eq!(r.current_id(100, &[10, 11]), None);
    assert_eq!(r.current_id(200, &[20, 21]), Some(44));
    assert_eq!(r.current_id(999, &[10, 11]), None);

    // Migrating an absent source leaves snapshot unchanged.
    let unchanged = r.snapshot();
    assert_eq!(r.migrate_id(999, &[], 300, &[11, 20]).unwrap(), None);
    assert_eq!(r.snapshot(), unchanged);

    // `update_id(..., None)` removes primary + aliases.
    r.update_id(200, &[20, 21], None).unwrap();
    assert_eq!(r.current_id(200, &[20, 21]), None);

    // `current_id` does NOT refresh stored seeds; `existing_id` refreshes ONLY the first matching key!
    let mut r = ResolvedIDs::new();
    let ids = r
        .resolve_model_entries(&[
            ModelIdSpec { primary: 100, aliases: &[10, 11] },
            ModelIdSpec { primary: 200, aliases: &[20, 21] },
        ])
        .unwrap();
    assert_eq!(ids, vec![0, 1]);
    let ids2 = r
        .resolve_model_entries(&[ModelIdSpec { primary: 100, aliases: &[10, 11] }])
        .unwrap();
    assert_eq!(ids2, vec![0]);

    let before = r.snapshot();
    assert_eq!(r.current_id(200, &[20, 21]), Some(1));
    assert_eq!(r.snapshot(), before);

    // Refresh only `Alias(20)` (primary `999` is absent, `Alias(20)` hits before `Alias(21)`).
    assert_eq!(r.existing_id(999, &[20, 21]), Some(1));
    r.collect();
    assert_eq!(r.current_id(999, &[20]), Some(1));
    assert_eq!(r.current_id(200, &[]), None);
    assert_eq!(r.current_id(999, &[21]), None);

    // Shared existing alias is accepted once in `used_stable_ids`; second claim allocates fresh ID.
    let mut r = ResolvedIDs::new();
    r.update_id(100, &[10, 11], Some(9000)).unwrap();
    let out = r
        .resolve_model_entries(&[
            ModelIdSpec { primary: 201, aliases: &[10] },
            ModelIdSpec { primary: 202, aliases: &[11] },
        ])
        .unwrap();
    assert_eq!(out, vec![9000, 0]);

    // Exact `0x22452cd34..0x22452cdc0` quirk: newly minted IDs are NOT inserted into `used_stable_ids`
    // on the allocation branch, so `[a, a, a]` yields `[0, 0, 1]`.
    let mut r = ResolvedIDs::new();
    let triple = r
        .resolve_model_entries(&[
            ModelIdSpec { primary: 100, aliases: &[10, 11] },
            ModelIdSpec { primary: 100, aliases: &[10, 11] },
            ModelIdSpec { primary: 100, aliases: &[10, 11] },
        ])
        .unwrap();
    assert_eq!(triple, vec![0, 0, 1]);

    // 60-frame deterministic PRNG model parity across generation wrap + collection + empty frame.
    let mut state: u64 = 0x26A4_3400_CAFE_BEEF;
    let mut next_u64 = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut native = ResolvedIDs::new();
    let mut ref_map: std::collections::BTreeMap<ModelKey, (u64, u32)> = Default::default();
    let mut ref_gen: u32 = 0xffff_ffff;
    let mut ref_pending: u64 = 0;

    for _frame in 0..60 {
        ref_gen = ref_gen.wrapping_add(1);
        let count = (next_u64() % 48 + 1) as usize;
        let mut prims = Vec::with_capacity(count);
        let mut alias_vecs = Vec::with_capacity(count);
        for _ in 0..count {
            prims.push(1000 + (next_u64() % 90));
            let n_alias = (next_u64() % 4) as usize;
            let mut av = Vec::with_capacity(n_alias);
            for _ in 0..n_alias {
                av.push(next_u64() % 96);
            }
            alias_vecs.push(av);
        }

        let mut used = std::collections::HashSet::new();
        let mut expected = Vec::with_capacity(count);
        for i in 0..count {
            let keys: Vec<ModelKey> = std::iter::once(ModelKey::Primary(prims[i]))
                .chain(alias_vecs[i].iter().copied().map(ModelKey::Alias))
                .collect();
            let hit_key = keys.iter().copied().find(|k| ref_map.contains_key(k));
            let mut val = hit_key.map(|k| ref_map[&k].0);
            if let (Some(k), Some(v)) = (hit_key, val) {
                ref_map.insert(k, (v, ref_gen));
            }
            if val.is_none() || used.contains(&val.unwrap()) {
                let fresh = ref_pending;
                ref_pending = ref_pending.wrapping_add(1);
                for k in keys {
                    ref_map.insert(k, (fresh, ref_gen));
                }
                val = Some(fresh);
            } else {
                used.insert(val.unwrap());
            }
            expected.push(val.unwrap());
        }

        let specs: Vec<ModelIdSpec<'_>> = (0..count)
            .map(|i| ModelIdSpec { primary: prims[i], aliases: &alias_vecs[i] })
            .collect();
        let actual = native.resolve_model_entries(&specs).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(native.generation(), ref_gen);
        assert_eq!(native.pending_next_id(), ref_pending);

        native.collect();
        ref_map.retain(|_, &mut (_, s)| s == ref_gen);
        let expected_rows: Vec<(ModelKey, u64, u32)> =
            ref_map.iter().map(|(&k, &(v, s))| (k, v, s)).collect();
        assert_eq!(native.snapshot(), expected_rows);
    }

    // Empty frame advances generation and expires every remaining mapping on `collect()`.
    assert_eq!(native.resolve_model_entries(&[]).unwrap(), Vec::<u64>::new());
    native.collect();
    assert!(native.is_empty());
}

#[test]
fn animation_listener_signed_gate_and_wraparound_match_26a434_arm64() {
    // `animationWasAdded` (`0x224995a94`) & `animationWasRemoved` (`0x224995aa8`).
    let mut rt = AnimationRuntime {
        animation_count: 0,
        is_pending_animation: true,
        phase: ResolvedPhase::PreparingDefault,
    };
    assert!(rt.should_continue_animating(), "is_pending_animation alone keeps animation active");

    rt.animation_was_added();
    assert_eq!(rt.animation_count, 1);
    assert!(!rt.is_pending_animation, "animationWasAdded clears isPendingAnimation");
    assert!(rt.should_continue_animating());

    rt.animation_was_added();
    assert_eq!(rt.animation_count, 2);
    assert!(!rt.animation_was_removed(), "2 -> 1 must NOT trigger zero-count invalidation");
    assert!(rt.animation_was_removed(), "1 -> 0 MUST trigger zero-count invalidation");
    assert!(!rt.should_continue_animating());

    // Signed negative counts (`subs x8, x8, #1` below 0, or wrap `i64::MAX -> i64::MIN`):
    assert!(!rt.animation_was_removed(), "0 -> -1 must NOT trigger zero-count invalidation");
    assert_eq!(rt.animation_count, -1);
    assert!(!rt.should_continue_animating(), "signed `cmp x8, #0; b.gt` treats negative as inactive");

    rt.animation_count = i64::MAX;
    rt.is_pending_animation = true;
    rt.animation_was_added();
    assert_eq!(rt.animation_count, i64::MIN);
    assert!(!rt.is_pending_animation);
    assert!(!rt.should_continue_animating());
}

#[test]
fn cow_fork_epoch_validation_and_transactional_container_rollback() {
    // 1. 1,024 COW forks of an unchanged parent (`C20` public cache soak check):
    //    parent incurs 0 COW copies, stale forks are rejected after an intervening commit.
    let mut arena: CacheArena<u64, u32> = CacheArena::new();
    arena.with_transaction(|fork| {
        let _ = fork.begin_pass();
        fork.entry_states.set_value(1, Some(100))?;
        fork.entry_states.set_value(2, Some(200))?;
        fork.item_states.set_value(1, Some(10))?;
        Ok(())
    })
    .unwrap();
    let baseline_stats = arena.stats();

    for i in 0..1024_u64 {
        let mut fork = arena.fork();
        let _ = fork.entry_states.remove(&1);
        fork.entry_states.set_value(3, Some(300 + i)).unwrap();
        assert_eq!(
            fork.entry_states.cow_copies() - baseline_stats.entry_cow_copies,
            1,
            "multiple writes on a single fork must copy at most once"
        );
        // Drop `fork` without committing: parent must remain untouched with 0 new COW copies!
        drop(fork);
    }
    assert_eq!(arena.stats(), baseline_stats);

    let mut stale_fork = arena.fork();
    stale_fork.entry_states.set_value(9, Some(900)).unwrap();
    arena
        .with_transaction(|fresh_fork| {
            fresh_fork.entry_states.set_value(2, Some(222))?;
            Ok(())
        })
        .unwrap();
    assert!(
        arena.commit(stale_fork).is_err(),
        "committing a fork from an older epoch must fail"
    );
    assert_eq!(arena.entry_states().peek(&2), Some(&222));
    assert_eq!(arena.entry_states().peek(&9), None);

    // 2. Transactional `GlassContainer` rollback (`C04` + `C05`) across invalid batches,
    //    capacity overflow (>256), non-monotonic time, and invalid pulse/kick timestamps.
    let frame = solid_frame(240, 160, [0.15, 0.18, 0.22, 1.0]);
    let mut container = GlassContainer::new();
    let e1 = GlassEntry {
        match_id: Some(500),
        ..GlassEntry::new(10, rrect([20.0, 20.0], [64.0, 40.0], 14.0))
    };
    let e2 = GlassEntry::new(20, rrect([100.0, 20.0], [64.0, 40.0], 14.0));
    container.submit(&[e1, e2], 0.0).unwrap();

    // Move e1 so it is actively mid-spring at t = 0.08s.
    let mut e1_moved = e1;
    e1_moved.rect.origin[0] = 36.0;
    container.submit(&[e1_moved, e2], 0.05).unwrap();
    assert!(container.advance(0.08).unwrap());
    let before_groups = container.resolve(&frame).unwrap();
    let before_stats = container.cache_stats();
    let before_rects: Vec<[f64; 2]> = before_groups
        .iter()
        .flat_map(|g| g.entries.iter().map(|e| e.rect.origin))
        .collect();

    // (a) Duplicate ID mid-batch after valid entry #0:
    assert!(container.submit(&[e1_moved, e1_moved], 0.10).is_err());
    assert_eq!(container.cache_stats(), before_stats);

    // (b) Invalid geometry (`size[0] = 0.0`) on entry #1 after valid entry #0:
    let mut bad = e2;
    bad.rect.size[0] = 0.0;
    assert!(container.submit(&[e1_moved, bad], 0.10).is_err());
    assert_eq!(container.cache_stats(), before_stats);

    // (c) Non-finite submission timestamp:
    assert!(container.submit(&[e1_moved, e2], f64::NAN).is_err());
    assert_eq!(container.cache_stats(), before_stats);

    // (d) Exceeding the 256-entry bound (`257` valid entries):
    let too_many: Vec<GlassEntry> = (0..257)
        .map(|id| GlassEntry::new(id, rrect([8.0, 8.0], [24.0, 24.0], 8.0)))
        .collect();
    assert!(container.submit(&too_many, 0.10).is_err());
    assert_eq!(container.cache_stats(), before_stats);

    // (e) Non-monotonic `advance(0.01)` (`0.01 < 0.08`) must roll back ALL springs:
    assert!(container.advance(0.01).is_err());
    assert_eq!(container.cache_stats(), before_stats);

    // (f) Invalid `trigger_scale_pulse` / `trigger_translation_kick` timestamps:
    assert!(container.trigger_scale_pulse(10, [0.5, 0.5], f64::NAN).is_err());
    assert!(container.trigger_translation_kick(10, [4.0, 0.0], f64::INFINITY).is_err());
    assert_eq!(container.cache_stats(), before_stats);

    let after_groups = container.resolve(&frame).unwrap();
    let after_rects: Vec<[f64; 2]> = after_groups
        .iter()
        .flat_map(|g| g.entries.iter().map(|e| e.rect.origin))
        .collect();
    assert_eq!(after_rects, before_rects);

    // 3. `BackdropTable` bounded active-surface policy (`DEFAULT_BACKDROP_CAPACITY = 16`):
    //    never silently evicts an active surface; explicit `remove` frees capacity.
    let mut btable: BackdropTable<u64> = BackdropTable::new();
    assert_eq!(btable.capacity(), DEFAULT_BACKDROP_CAPACITY);
    let profile = AdaptiveProfile {
        adaptive_v2_enabled: true,
        ..AdaptiveProfile::default()
    };
    let recipe = SdrRecipe {
        role: RecipeRole::Regular,
        appearance: Appearance::Dark,
        dimensions: Dimensions { minimum: Some(36.0), largest_area_minimum: Some(36.0) },
        diffusion: 0.5,
        tint: None,
        style: BackgroundStyle::default(),
    };
    let obs = Some(PixelRect { x: 4, y: 4, width: 20, height: 20 });
    for id in 0..(DEFAULT_BACKDROP_CAPACITY as u64) {
        btable.update(id, &recipe, profile, 0, &frame, obs).unwrap();
    }
    assert_eq!(btable.len(), DEFAULT_BACKDROP_CAPACITY);
    assert!(
        btable.update(999, &recipe, profile, 0, &frame, obs).is_err(),
        "17th active surface must be rejected rather than evicting an active surface"
    );
    for id in 0..(DEFAULT_BACKDROP_CAPACITY as u64) {
        assert!(btable.contains(&id));
    }
    // Out-of-bounds observation on an existing surface fails without corrupting its stored state.
    let before_s0 = *btable.get(&0).unwrap();
    assert!(
        btable
            .update(
                0,
                &recipe,
                profile,
                0,
                &frame,
                Some(PixelRect { x: 999, y: 999, width: 20, height: 20 }),
            )
            .is_err()
    );
    assert_eq!(*btable.get(&0).unwrap(), before_s0);

    assert!(btable.remove(&0));
    btable.update(999, &recipe, profile, 0, &frame, obs).unwrap();
    assert_eq!(btable.len(), DEFAULT_BACKDROP_CAPACITY);
    btable.clear();
    assert!(btable.is_empty());
}

#[test]
fn c20_1024_round_soak_churn_maintains_constant_bounded_state() {
    let frame = solid_frame(320, 180, [0.85, 0.86, 0.88, 1.0]);
    let mut container = GlassContainer::new();
    let mut t = 0.0_f64;

    let mut settled_entries_at_64 = 0_usize;
    let mut settled_items_at_64 = 0_usize;
    let mut settled_rids_at_64 = 0_usize;

    for round in 1..=1024_u64 {
        t += 1.0 / 60.0;
        let base_id = (round % 8) * 100 + round;
        let match_slot = round % 4;
        let anchor_entry = GlassEntry {
            adaptive: true,
            ..GlassEntry::new(1, rrect([24.0, 40.0], [88.0, 44.0], 22.0))
        };
        let morph_entry = GlassEntry {
            match_id: Some(10_000 + match_slot),
            adaptive: true,
            ..GlassEntry::new(
                base_id,
                rrect(
                    [120.0 + ((round % 5) as f64) * 12.0, 42.0],
                    [52.0, 40.0],
                    20.0,
                ),
            )
        };
        let transient_entry = GlassEntry::new(
            20_000 + round,
            rrect([60.0, 100.0], [40.0, 36.0], 18.0),
        );

        if round % 17 == 0 {
            // Inject an invalid submission periodically to prove rollback leaves zero leaks.
            let mut invalid = transient_entry;
            invalid.opacity = 2.0;
            assert!(container.submit(&[anchor_entry, invalid], t).is_err());
        }

        if round % 3 == 0 {
            container.submit(&[anchor_entry, morph_entry], t).unwrap();
        } else {
            container
                .submit(&[anchor_entry, morph_entry, transient_entry], t)
                .unwrap();
        }

        if round % 11 == 0 {
            let _ = container.trigger_scale_pulse(1, [0.5, 0.5], t).unwrap();
            let _ = container.trigger_translation_kick(1, [3.0, -2.0], t).unwrap();
        }

        let _ = container.advance(t).unwrap();
        let groups = container.resolve(&frame).unwrap();
        assert!(!groups.is_empty());

        let stats = container.cache_stats();
        assert!(stats.live_entries <= MAX_CACHE_ENTRIES);
        assert!(stats.live_items <= MAX_CACHE_ENTRIES);
        // Even during continuous non-stop churn (rounds 65..255, 257..511, 513..1023),
        // `ResolvedIDs` must stay strictly bounded (`<= 2 * MAX_CACHE_ENTRIES + 8`).
        assert!(
            stats.live_resolved_ids <= MAX_CACHE_ENTRIES * 2 + 8,
            "unbounded ResolvedIDs growth at round {round}: {}",
            stats.live_resolved_ids
        );

        if matches!(round, 64 | 256 | 512 | 1024) {
            // Settle to steady state with the 2 canonical entries (`anchor_entry` + `morph_entry`).
            container.submit(&[anchor_entry, morph_entry], t).unwrap();
            for _ in 0..8 {
                t += 0.45;
                let _ = container.advance(t).unwrap();
            }
            assert!(!container.advance(t).unwrap());
            let settled = container.cache_stats();
            assert_eq!(settled.phase, ResolvedPhase::Idle);
            assert_eq!(settled.animation_count, 0);
            assert!(!settled.is_pending_animation);
            assert_eq!(settled.live_entries, 2);
            assert_eq!(settled.live_items, 2);
            // `anchor_entry` has 1 Primary; `morph_entry` has 1 Primary + 1 Alias = 3 total!
            assert_eq!(settled.live_resolved_ids, 3);

            if round == 64 {
                settled_entries_at_64 = settled.live_entries;
                settled_items_at_64 = settled.live_items;
                settled_rids_at_64 = settled.live_resolved_ids;
            } else {
                assert_eq!(settled.live_entries, settled_entries_at_64);
                assert_eq!(settled.live_items, settled_items_at_64);
                assert_eq!(settled.live_resolved_ids, settled_rids_at_64);
            }
        }
    }

    // Drain completely to empty and verify zero remaining entries, items, or ID mappings.
    t += 1.0 / 60.0;
    container.submit(&[], t).unwrap();
    for _ in 0..8 {
        t += 0.45;
        let _ = container.advance(t).unwrap();
    }
    assert!(!container.advance(t).unwrap());
    let empty_stats = container.cache_stats();
    assert_eq!(empty_stats.live_entries, 0);
    assert_eq!(empty_stats.live_items, 0);
    assert_eq!(empty_stats.live_resolved_ids, 0);
    assert_eq!(empty_stats.animation_count, 0);
    assert_eq!(empty_stats.phase, ResolvedPhase::Idle);
}
