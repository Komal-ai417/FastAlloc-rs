# FastAlloc C++ → Rust test parity

Every test case of the C++ GTest suite (`tests/` + `tests/audit/`, 197 cases
in 17 files) has a counterpart in this port. The table lists each C++ case
and where it lives now; Rust-only extras follow at the end.

## Validate suites

### `test_main.cpp` → `tests/test_api.rs`

| C++ (FastAllocTest) | Rust |
|---|---|
| BasicAllocation | `basic_allocation` |
| LargeAllocation | `large_allocation` |
| MultipleAllocations | `multiple_allocations` |
| ReallocAndCalloc | `realloc_and_calloc` |
| MultiThreading | `multi_threading` (larger version: `test_concurrency::eight_threads_rapid_slab_allocations`) |

### `test_api.cpp` → `tests/test_api.rs` (+ 1 case in `test_debug_aids.rs`)

| C++ (ApiTest) | Rust |
|---|---|
| MallocFreeBasic | `malloc_free_basic` |
| FreeNullIsNoop | `free_null_is_noop` |
| FreeNonCanonicalPointerIsDroppedNotFatal | `free_non_canonical_pointer_is_dropped_not_fatal` |
| FreeSizedWrongHintRoutesToTrueClass | `free_sized_wrong_hint_routes_to_true_class` |
| FreeWithCorruptLargeHeaderIsDroppedNotCached | `test_debug_aids::corrupt_large_header_is_dropped_not_cached` |
| ForeignPointerIsNotTakenForALargeBlock | `foreign_pointer_is_not_taken_for_a_large_block` |
| FreeNonCanonicalHighPointerIsDroppedNotFatal | `free_non_canonical_high_pointer_is_dropped_not_fatal` |
| FreeOfAnAddressOutsideTheAllocatorMemoryIsDroppedNotFatal | `test_debug_aids::release_mode_survives_stack_and_foreign_frees`, `every_mode_survives_non_plausible_frees` |
| RangeBoundsAreRejectedAndEveryBlockLiesInside | `range_bounds_rejected_and_blocks_lie_inside` |
| FreeMisalignedPointerIsDroppedNotFatal | `free_misaligned_pointer_is_dropped_not_fatal` |
| AllReturnsPassFullPlausibility | `all_returns_pass_full_plausibility` |
| MallocZeroReturnsUniqueNonNull | `malloc_zero_returns_unique_non_null` |
| CallocZeroSizeReturnsNonNull | `calloc_zero_size_returns_non_null` |
| CallocZeroesMemory | `calloc_zeroes_memory` |
| CallocOverflowGuard | `calloc_overflow_guard` |
| ReallocNullActsAsMalloc | `realloc_null_acts_as_malloc` |
| ReallocZeroActsAsFree | `realloc_zero_acts_as_free` |
| Alignment16ForAllSizes | `alignment_16_for_all_sizes` |
| EveryByteOfRequestedImageIsWritable | `every_byte_of_requested_image_is_writable` |
| UniquePointers | `unique_pointers` |
| FreeSizedMatchesFree | `free_sized_matches_free` |
| FreeSizedNullIsNoop | `free_sized_null_is_noop` |
| FreeSizedWrongHintFallsBackSafely | `free_sized_wrong_hint_falls_back_safely` |
| ReallocGrowsAndShrinksData | `realloc_grows_and_shrinks_data` |
| ReallocFailurePreservesOriginal | `realloc_failure_preserves_original` |
| StatsBasics | `stats_basics` |

### `test_aligned.cpp` → `tests/test_aligned.rs`

| C++ (AlignedTest) | Rust |
|---|---|
| NaturalAlignmentDelegates | `natural_alignment_returns_malloc_pointer` |
| CommonAlignments | `all_supported_alignments_hold` |
| AlignmentWithOddSizes | `alignment_with_odd_sizes` |
| LargeAlignedAllocation | `large_aligned_allocation` |
| ReallocPreservesAlignment | `realloc_preserves_alignment` |
| ReallocShrinkKeepsPointer | `realloc_shrink_keeps_pointer` |
| InvalidAlignmentsRejected | `zero_alignment_is_einval` + `non_power_of_two_alignment_is_einval` + `too_large_alignment_is_einval` |
| ZeroSizeAligned | `aligned_zero_size_returns_unique_pointer` |
| ManyAlignedBlocks | `aligned_blocks_free_through_fast_free` |
| MixedAlignedAndRegular | `mixed_aligned_and_regular` |

### `test_concurrency.cpp` → `tests/test_concurrency.rs`

| C++ (ConcurrencyTest) | Rust |
|---|---|
| CrossThreadFreeSinglePair | `cross_thread_frees_exercise_the_mpsc_handoff` |
| CrossThreadFreeProducerConsumer | `producer_consumer_churn` |
| ThreadExitFlushesCaches | `threads_create_and_destroy_caches_symmetrically` |
| HighContentionChurn | `contended_same_class_churn`, `mixed_size_contended_churn` |
| CrossThreadRealloc | `realloc_from_multiple_threads` |
| PendingQueuePushesAreCounted | `pending_queue_pushes_are_counted` |

### `test_debug_aids.cpp` → `tests/test_debug_aids.rs`

| C++ | Rust |
|---|---|
| DoubleFreeIsDetected | `double_free_aborts` |
| DoubleFreeLargeIsDetected | `corrupt_large_header_aborts` |
| ReallocOfFreedBlockIsDetected | `realloc_of_freed_block_is_detected` |
| ReallocOfFreedAlignedBlockIsDetected | `realloc_of_freed_aligned_block_is_detected` |
| InvalidFreeStackPointerIsDetected | `invalid_free_of_stack_object_aborts` |
| InvalidFreeOfLowAlignedAddressIsDetected | `invalid_free_of_low_aligned_address_is_detected` |
| BufferOverflowRearCanaryIsDetected | `rear_red_zone_detects_overflow` |
| BufferUnderflowFrontCanaryIsDetected | `front_canary_detects_underflow` |
| LargeBlockUnderflowDestroysHeader | `large_block_underflow_destroys_header` |
| UseAfterFreeWriteIsDetectedOnReuse | `poison_detects_use_after_free_write` |
| StaleWriteIntoSlabFreeListIsDetected | `stale_write_into_slab_free_list_is_detected` |
| BlockNamingAnotherSlabIsRejectedAtFree | `block_naming_another_slab_is_rejected_at_free` |
| BlockNamingAnotherSlabIsRejectedAtFlush | `block_naming_another_slab_is_rejected_at_flush` |
| BlockNamingALiveBlockIsDetected | `block_naming_a_live_block_is_detected` |
| LeakRegistryTracksLiveBlocks | `leak_dump_reports_live_blocks` |
| StatsReportPeak | `stats_report_peak` (stronger: `test_stats_balance::peak_live_is_monotone_and_sane`) |
| ExactSizeWritesNeverTrip | `exact_size_writes_never_trip` |
| ViolationHandlerHook | `handler_install_and_restore` (+ the handler contract every `expect_violation` relies on) |
| LogLevelSetGet | `log_level_set_get` (needs `logging`; `debug-mode` implies it) |
| LogLevelNoopInRelease | `log_level_noop_without_logging` |
| DumpLeaksDoesNotCrash | `leak_dump_reports_live_blocks` |
| AlignedReallocShrinkUpdatesRegistry | `aligned_realloc_shrink_updates_registry` |

The release-mode companions (`corrupted_block_is_dropped_and_allocator_survives`,
`corrupt_large_header_is_dropped_not_cached`, `double_free_is_dropped_safely`,
`release_mode_survives_stack_and_foreign_frees`, `every_mode_survives_non_plausible_frees`,
`corrupt_block_header_aborts` / `corrupt_large_header_aborts` debug arms) carry the
same misuses through the non-instrumented build.

### `test_env_tunables.cpp` → `tests/test_env_tunables.rs`

| C++ | Rust |
|---|---|
| AcceptedTextIsTheLimitInBytes | `page_cache_limit_parse` (accepted rows) |
| RejectedTextIsTheDefault | `page_cache_limit_parse` (rejected rows) |
| ByteProductFitsTheNarrowSizeType | `page_cache_limit_parse` (digit-product overflow row) |
| PageCacheMbRejectedValuesFallBackToTheDefault | `fresh_process_applies_default_cap_when_bogus` |
| PageCacheMbAcceptedValuesAreTheLimit | `fresh_process_applies_one_megabyte_cap` |
| FA_PAGE_CACHE_MB accepted / rejected pair | `env_cap_large_cap_keeps_memory` + the parse cases |

### `test_file_access.cpp` → `tests/test_file_access.rs`

| C++ (FileAccess) | Rust |
|---|---|
| TheAllocatorOpensNoFile | `the_allocator_opens_no_file_and_ignores_the_cpu_paging_capability` (runs `src/bin/file_access_probe.rs`, linked `--wrap=fopen/open/openat`) |
| AddressRangeIgnoresTheCpuPagingCapability | same test (both case statuses asserted) |

### `test_large.cpp` → `tests/test_large.rs`

| C++ (LargeAllocTest) | Rust |
|---|---|
| BasicLargeRoundTrip | `basic_large_allocation` |
| CacheReusesExactSamePointer | `large_tls_cache_recycles_spans` |
| CacheServesMultipleSizes | `large_sizes_across_spans` / `large_allocs_are_distinct` |
| ReallocGrowWithinPageSlackKeepsPointer | `large_realloc_grow_in_place_or_moves_data` |
| ReallocGrowAcrossPagesPreservesData | `large_realloc_grow_in_place_or_moves_data` |
| ReallocShrinkReleasesPagesInPlace | `large_realloc_shrink_releases_pages` |
| ReallocToImpossibleSizesReturnsNull | `test_oom::unrepresentable_sizes_fail_like_oom` |
| PageCachePurgeReleasesMemory | `purge_returns_page_cache_to_os` |
| HugeAllocation | `large_blocks_survive_many_cycles` |
| OverflowGuardLarge | `extreme_size_sweep` (stress) + `unrepresentable_sizes_fail_like_oom` |

### `test_oom.cpp` → `tests/test_oom.rs`

| C++ (OomTest) | Rust |
|---|---|
| SmallAllocationFailsCleanly | `oom_small_allocation_fails_cleanly_with_held_blocks` |
| LargeAllocationFailsCleanly | `oom_fails_cleanly_with_null` |
| ExistingMemoryStaysValidDuringOom | `existing_memory_stays_valid_during_oom` |
| OomCountdownActuallyCounts | `countdown_decrements_and_recovers` |
| AllocatorUsableAfterRepeatedOom | `many_repeated_oom_rounds_stay_usable` |
| ThreadCacheStillServesFastPathDuringOom | `oom_slow_path_only` |
| RefusedAllocationReportsErrno | `refused_allocation_reports_errno` |
| ReallocFailureReportsErrnoAndKeepsTheBlock | `oom_realloc_failure_reports_errno_and_keeps_block` (+ `oom_realloc_failure_preserves_original`) |

### `test_override_new.cpp` → `tests/test_global_allocator.rs`

The C++ suite exercises the global `operator new`/`delete` override; the Rust
equivalent of that integration is `#[global_allocator]`:

| C++ (OverrideNew) | Rust |
|---|---|
| PlainNewDeleteRoutesThroughFastAlloc | `boxed_values` |
| NothrowNewPlusPlainDeleteIsConsistent | `boxed_values` (Rust has no nothrow Box; the OOM path is `oom_*`) |
| NothrowNewReturnsNullOnImpossibleSize | `unrepresentable_sizes_fail_like_oom` (test_oom) |
| AlignedNewDeleteFamilyRoutesThroughFastAlloc | `over_aligned_types` |
| AlignedNothrowNew* (constructor-throw release paths) | n/a in Rust (no throwing constructors); the drop-path equivalent is `leak_and_reclaim` |
| AlignedArrayWithElementCountRoundTrips | `vec_growth_and_data_integrity` |
| UnsupportedAlignmentThrowsWithoutRunningTheNewHandler | `too_large_alignment_is_einval` (test_aligned) |
| VectorOfOverAlignedElements | `over_aligned_types`, `vec_growth_and_data_integrity` |
| StringAndChurnUnderOverride | `string_formatting`, `hashmap_and_collections`, `channels_and_threads`, `zero_sized_and_odd_sizes`, `stdlib_smoke_after_everything` |

### `test_size_classes.cpp` → `tests/test_size_classes.rs`

| C++ (SizeClassTest) | Rust |
|---|---|
| AllClassBoundaries | `size_to_class_boundaries`, `boundary_sizes_all_work` |
| HighClassBoundaries | `size_to_class_boundaries` |
| ThresholdIsExactly8176 | `max_small_request_boundary` |
| ManyBlocksSameClass | `same_size_returns_through_the_same_class` |
| MixedSizesInterleaved | `class_count_and_sizes` (+ `test_stress::randomized_tagged_churn_single_thread`) |
| ReallocAcrossClasses | `usable_size_never_below_request` (+ `test_api::realloc_grows_and_shrinks_data`) |
| ReallocSmallToLargeAndBack | `large_realloc_grow_in_place_or_moves_data` |

### `test_stats_balance.cpp` → `tests/test_stats_balance.rs`

| C++ (StatsBalanceTest) | Rust |
|---|---|
| ReallocGrowShrinkFreeNetsToZero | `realloc_counter_moves`, `live_bytes_return_to_baseline` |
| CrossThreadPeakSanity | `peak_live_is_monotone_and_sane`, `purge_thread_cache_flushes_tls_bins` |

### `test_stress.cpp` → `tests/test_stress.rs`

| C++ (StressTest) | Rust |
|---|---|
| SmallBlockChurn | `randomized_tagged_churn_single_thread` |
| MixedClasses | `randomized_tagged_churn_single_thread` |
| WithRealloc | `interleaved_realloc_chains` |
| LargeBlockChurn | `extreme_size_sweep` |
| MultithreadedSoak | `multi_threaded_stress_with_tags` |
| FreeInReverseOrder | `burst_then_free_storm` (releases the whole live set in reverse) |
| InterleavedFreeOrder | `round_robin_free_order` |

## Audit suites (file-for-file)

| C++ file | Rust file | cases |
|---|---|---|
| `audit/test_audit_functional.cpp` | `tests/test_audit_functional.rs` | 15 |
| `audit/test_audit_property.cpp` | `tests/test_audit_property.rs` | 6 |
| `audit/test_audit_differential.cpp` | `tests/test_audit_differential.rs` | 31 |
| `audit/test_audit_concurrency.cpp` | `tests/test_audit_concurrency.rs` | 11 |
| `audit/test_audit_slab_oom_frag.cpp` | `tests/test_audit_slab_oom_frag.rs` | 11 |

Each audit case kept its C++ name in snake_case (e.g.
`AuditMemory.StaleLinkInSlabFreeListUnmappedAddress` →
`stale_link_in_slab_free_list_unmapped_address`); the property and
differential streams replay bit-exact mt19937 sequences.

## Rust-only extras (no C++ counterpart)

- `tests/test_probes.rs` — drives the 10 `scripts/probe_*.cpp` ports
  (`src/bin/probe_*.rs`) as tests, including `FASTALLOC_PAGE_CACHE_MB`
  argument variants.
- `tests/test_aligned.rs::realloc_grow_across_classes_preserves_alignment_and_data`,
  `aligned_alloc_stats_move`.
- `tests/test_large.rs::page_cache_recycles_spans_across_threads`,
  `mixed_small_and_large_interleaved`, `large_allocs_are_distinct`,
  `large_stats_move`.
- `tests/test_stats_balance.rs` — the exact-delta balance set
  (`alloc_free_counters_balance`, `os_counters_track_page_traffic`, ...).
- `tests/test_concurrency.rs::thread_lifecycle_storm`,
  `contended_same_class_churn`, `mixed_size_contended_churn`.
- `tests/test_oom.rs::oom_calloc_returns_null`.
- 2 library unit tests (page-cache limit, arena bookkeeping).
- `examples/smoke.rs`, `src/bin/fuzz_standalone.rs` (fuzz),
  `src/bin/bench_*` (benchmarks).

## Totals

| Configuration | cases |
|---|---|
| C++ GTest suite | 197 |
| Rust release (`cargo test --release`) | 209 |
| Rust `--features debug-mode` | 148 (validate tier only; the audit tier is excluded under the debug registry by design, like the C++ ctest registration) |
