/// Runtime diagnostic counters and test hooks observed by hot-path regression tests.
struct HotPathDiagnostics: Sendable {
    var skippedRedundantExactClauseCount = 0
    var nonZenzaiExactClauseFallbackCount = 0
    var engineRuntimeConfigureCallCount = 0
    var zenzaiDiagnosticDetailsBuildCount = 0
    var pendingConsonantPrefixCacheHitCount = 0
    var pendingConsonantPrefixCacheStoreCount = 0
    var allowNonZenzaiPendingConsonantPrefixCache = false

    mutating func resetCounters() {
        skippedRedundantExactClauseCount = 0
        nonZenzaiExactClauseFallbackCount = 0
        engineRuntimeConfigureCallCount = 0
        zenzaiDiagnosticDetailsBuildCount = 0
        pendingConsonantPrefixCacheHitCount = 0
        pendingConsonantPrefixCacheStoreCount = 0
    }
}

@MainActor var hotPathDiagnostics = HotPathDiagnostics()
