import Foundation
import KanaKanjiConverterModule

private func executableDirectoryURL() -> URL? {
    guard let executablePath = CommandLine.arguments.first, !executablePath.isEmpty else {
        return nil
    }
    return URL(filePath: executablePath).deletingLastPathComponent()
}

private let fallbackDictionaryURL =
    executableDirectoryURL()?.appendingPathComponent("Dictionary", isDirectory: true)
    ?? URL(filePath: FileManager.default.currentDirectoryPath)

/// Single `@MainActor` owner for mutable server runtime, composition, learning,
/// and dictionary cache state. Production code accesses `serverState` directly
/// so mutations happen in place on the main actor without extra copies or locks.
@MainActor
final class ServerState {
    // MARK: - Converter & Runtime
    var converterDictionaryURL = fallbackDictionaryURL
    var converterBaseDictionaryURL = fallbackDictionaryURL
    var converterPreloadDictionary = false
    var converter = KanaKanjiConverter(
        dictionaryURL: fallbackDictionaryURL,
        preloadDictionary: false
    )
    var execURL = URL(filePath: "")
    var config: [String: Any] = [
        "enable": false,
        "profile": "",
        "backend": "cpu",
        "experimentalTypoCorrection": false,
    ]
    var cachedConverterRuntimeDirectoryURL: URL?
    var cachedCpuZenzaiBackendSupported: Bool?
    var engineRuntimeGpuLayerCount: Int32 = 0
    var hasConfiguredEngineRuntimeGpuLayerCount = false
    var lastConfigApplySucceeded = true

    // MARK: - Composition & Input
    var composingText = ComposingText()
    var composingTextSnapshots: [ComposingText] = []
    var currentInputStyle: InputStyle = .roman2kana
    var currentRomajiInputTable: InputTable = .defaultRomanToKana
    var customRomajiTableEnabled = false
    var currentRequestId: UInt64 = 0

    // MARK: - Learning & Dictionaries
    var currentLearningType: LearningType = .inputAndOutput
    var currentLearningMemoryDirectoryURL: URL?
    var learningCandidateCache = LearningCandidateCache()
    var learningSelectionOverrides: [String: String] = [:]
    var learningSelectionOverridesSaveDebounceSeconds: TimeInterval = 0.5
    var reconversionDictionary = ReconversionDictionary()
    var emojiTextReplacerCache = EmojiTextReplacerCache()
    var activeBundledDictionaryMode = BundledDictionaryMode.both
    var bundledDictionaryConfigurationInitialized = false
    var pendingBundledDictionaryConfiguration: PreparedBundledDictionaries?
    var mixedInputConversionCache: MixedInputConversion?

    // MARK: - Candidate Ranking & Prefix Cache
    // Request exact-clause supplements only when boundary-matched candidates are sparse.
    var cursorPrefixExactClauseSupplementCandidateThreshold = 5
    var currentPendingRomajiConsonantPrefixes: Set<String> = defaultPendingRomajiConsonantPrefixes
    var pendingConsonantPrefixCache: PendingConsonantPrefixCacheEntry?
    var pendingConsonantPrefixCacheGeneration: UInt64 = 0
}

@MainActor let serverState = ServerState()

// MARK: - Test compatibility accessors
// Production sources read and mutate `serverState` directly; these forwarding
// accessors preserve existing `@testable import` test harnesses without adding
// separate stored globals.

@MainActor var converterDictionaryURL: URL {
    get { serverState.converterDictionaryURL }
    set { serverState.converterDictionaryURL = newValue }
}

@MainActor var converterBaseDictionaryURL: URL {
    get { serverState.converterBaseDictionaryURL }
    set { serverState.converterBaseDictionaryURL = newValue }
}

@MainActor var converterPreloadDictionary: Bool {
    get { serverState.converterPreloadDictionary }
    set { serverState.converterPreloadDictionary = newValue }
}

@MainActor var converter: KanaKanjiConverter {
    get { serverState.converter }
    set { serverState.converter = newValue }
}

@MainActor var composingText: ComposingText {
    get { serverState.composingText }
    set { serverState.composingText = newValue }
}

@MainActor var composingTextSnapshots: [ComposingText] {
    get { serverState.composingTextSnapshots }
    set { serverState.composingTextSnapshots = newValue }
}

@MainActor var currentInputStyle: InputStyle {
    get { serverState.currentInputStyle }
    set { serverState.currentInputStyle = newValue }
}

@MainActor var currentRomajiInputTable: InputTable {
    get { serverState.currentRomajiInputTable }
    set { serverState.currentRomajiInputTable = newValue }
}

@MainActor var customRomajiTableEnabled: Bool {
    get { serverState.customRomajiTableEnabled }
    set { serverState.customRomajiTableEnabled = newValue }
}

@MainActor var currentLearningType: LearningType {
    get { serverState.currentLearningType }
    set { serverState.currentLearningType = newValue }
}

@MainActor var currentLearningMemoryDirectoryURL: URL? {
    get { serverState.currentLearningMemoryDirectoryURL }
    set { serverState.currentLearningMemoryDirectoryURL = newValue }
}

@MainActor var learningCandidateCache: LearningCandidateCache {
    get { serverState.learningCandidateCache }
    set { serverState.learningCandidateCache = newValue }
}

@MainActor var learningSelectionOverrides: [String: String] {
    get { serverState.learningSelectionOverrides }
    set { serverState.learningSelectionOverrides = newValue }
}

@MainActor var learningSelectionOverridesSaveDebounceSeconds: TimeInterval {
    get { serverState.learningSelectionOverridesSaveDebounceSeconds }
    set { serverState.learningSelectionOverridesSaveDebounceSeconds = newValue }
}

@MainActor var reconversionDictionary: ReconversionDictionary {
    get { serverState.reconversionDictionary }
    set { serverState.reconversionDictionary = newValue }
}

@MainActor var emojiTextReplacerCache: EmojiTextReplacerCache {
    get { serverState.emojiTextReplacerCache }
    set { serverState.emojiTextReplacerCache = newValue }
}

@MainActor var execURL: URL {
    get { serverState.execURL }
    set { serverState.execURL = newValue }
}

@MainActor var config: [String: Any] {
    get { serverState.config }
    set { serverState.config = newValue }
}

@MainActor var cursorPrefixExactClauseSupplementCandidateThreshold: Int {
    get { serverState.cursorPrefixExactClauseSupplementCandidateThreshold }
    set { serverState.cursorPrefixExactClauseSupplementCandidateThreshold = newValue }
}

@MainActor var engineRuntimeGpuLayerCount: Int32 {
    get { serverState.engineRuntimeGpuLayerCount }
    set { serverState.engineRuntimeGpuLayerCount = newValue }
}

@MainActor var lastConfigApplySucceeded: Bool {
    get { serverState.lastConfigApplySucceeded }
    set { serverState.lastConfigApplySucceeded = newValue }
}

@MainActor var currentPendingRomajiConsonantPrefixes: Set<String> {
    get { serverState.currentPendingRomajiConsonantPrefixes }
    set { serverState.currentPendingRomajiConsonantPrefixes = newValue }
}

@MainActor var pendingConsonantPrefixCache: PendingConsonantPrefixCacheEntry? {
    get { serverState.pendingConsonantPrefixCache }
    set { serverState.pendingConsonantPrefixCache = newValue }
}

@MainActor var pendingConsonantPrefixCacheGeneration: UInt64 {
    get { serverState.pendingConsonantPrefixCacheGeneration }
    set { serverState.pendingConsonantPrefixCacheGeneration = newValue }
}

@MainActor var activeBundledDictionaryMode: BundledDictionaryMode {
    get { serverState.activeBundledDictionaryMode }
    set { serverState.activeBundledDictionaryMode = newValue }
}

@MainActor var bundledDictionaryConfigurationInitialized: Bool {
    get { serverState.bundledDictionaryConfigurationInitialized }
    set { serverState.bundledDictionaryConfigurationInitialized = newValue }
}

@MainActor var pendingBundledDictionaryConfiguration: PreparedBundledDictionaries? {
    get { serverState.pendingBundledDictionaryConfiguration }
    set { serverState.pendingBundledDictionaryConfiguration = newValue }
}

@MainActor var mixedInputConversionCache: MixedInputConversion? {
    get { serverState.mixedInputConversionCache }
    set { serverState.mixedInputConversionCache = newValue }
}
