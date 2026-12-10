import Foundation
import KanaKanjiConverterModule
import ffi

func applicationDataDirectoryURL(
    appDataPath: String?,
    temporaryDirectoryURL: URL
) -> URL {
    if let appDataPath,
       !appDataPath.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
        return URL(filePath: appDataPath)
            .appendingPathComponent("Azookey", isDirectory: true)
    }

    return temporaryDirectoryURL.appendingPathComponent("Azookey", isDirectory: true)
}

func applicationDataDirectoryURL() -> URL {
    applicationDataDirectoryURL(
        appDataPath: ProcessInfo.processInfo.environment["APPDATA"],
        temporaryDirectoryURL: FileManager.default.temporaryDirectory
    )
}

func engineRuntimeDirectoryURL(
    appDataPath: String?,
    temporaryDirectoryURL: URL
) -> URL {
    applicationDataDirectoryURL(
        appDataPath: appDataPath,
        temporaryDirectoryURL: temporaryDirectoryURL
    ).appendingPathComponent("EngineRuntime", isDirectory: true)
}

func settingsPath() -> URL {
    applicationDataDirectoryURL().appendingPathComponent("settings.json")
}

private func readAppSettings(at path: URL) throws -> AppSettings {
    let data = try Data(contentsOf: path)
    return try JSONDecoder().decode(AppSettings.self, from: data)
}

@MainActor private var cachedConverterRuntimeDirectoryURL: URL?
@MainActor private var cachedCpuZenzaiBackendSupported: Bool?

@MainActor private func invalidateCachedEnvironment() {
    cachedConverterRuntimeDirectoryURL = nil
    cachedCpuZenzaiBackendSupported = nil
}

@MainActor func converterRuntimeDirectoryURL() -> URL {
    if let cachedConverterRuntimeDirectoryURL {
        return cachedConverterRuntimeDirectoryURL
    }
    let resolved = engineRuntimeDirectoryURL(
        appDataPath: ProcessInfo.processInfo.environment["APPDATA"],
        temporaryDirectoryURL: FileManager.default.temporaryDirectory
    )
    cachedConverterRuntimeDirectoryURL = resolved
    return resolved
}

@MainActor private func ensureConverterRuntimeDirectory() {
    let runtimeDirectoryURL = converterRuntimeDirectoryURL()
    do {
        try FileManager.default.createDirectory(
            at: runtimeDirectoryURL,
            withIntermediateDirectories: true
        )
    } catch {
        serverLog(
            "WARN",
            "Failed to create engine runtime directory \(runtimeDirectoryURL.path): \(error)"
        )
    }
}

func normalizedZenzaiBackend(_ backend: String?) -> String {
    (backend ?? "cpu")
        .trimmingCharacters(in: .whitespacesAndNewlines)
        .lowercased()
}

private func shouldOffloadZenzaiToGpu(zenzaiEnabled: Bool, backend: String?) -> Bool {
    let normalizedBackend = normalizedZenzaiBackend(backend)
    return zenzaiEnabled && !normalizedBackend.isEmpty && normalizedBackend != "cpu"
}

// Last configuration dispatched to the SDK, not a detected offload result.
@MainActor var engineRuntimeGpuLayerCount: Int32 = 0
@MainActor private var hasConfiguredEngineRuntimeGpuLayerCount = false

@MainActor func configureEngineRuntime() {
    let shouldOffloadToGpu = shouldOffloadZenzaiToGpu(
        zenzaiEnabled: currentRuntimeZenzaiEnabled(),
        backend: config["backend"] as? String
    )
    let layers: Int32 = shouldOffloadToGpu ? Int32.max : 0
    if hasConfiguredEngineRuntimeGpuLayerCount && engineRuntimeGpuLayerCount == layers {
        return
    }
    KanaKanjiConverterEngineRuntime.configure(gpuLayerCount: layers)
    engineRuntimeGpuLayerCount = layers
    hasConfiguredEngineRuntimeGpuLayerCount = true
    hotPathDiagnostics.engineRuntimeConfigureCallCount += 1
}

/// All runtime Zenzai conversion paths share the same `requestRichCandidates` setting so
/// KKC's `zenzaiCacheMode == options.zenzaiMode` check never discards `ZenzaiCache` when
/// transitioning between live typing (`get_composed_text_impl`) and clause navigation
/// (`getComposedTextForCursorPrefix`). Candidate diversity is supplied by `normalNBestSupplement`
/// (plus `exactClause` in cursor-prefix mode).
let serverRuntimeRequestRichCandidates = false

func makeConvertRequestOptions(
    context: String,
    rightContext: String = "",
    zenzaiEnabled: Bool,
    requestRichCandidates: Bool = true,
    runtimeDirectoryURL: URL,
    textReplacer: TextReplacer,
    zenzaiWeightURL: URL,
    profile: String,
    learningType: LearningType = .nothing,
    learningMemoryDirectoryURL: URL? = nil,
    experimentalKeyboardTypoCorrection: Bool = false
) -> ConvertRequestOptions {
    return ConvertRequestOptions(
        requireJapanesePrediction: .disabled,
        requireEnglishPrediction: .disabled,
        keyboardLanguage: .ja_JP,
        learningType: learningType,
        memoryDirectoryURL: learningMemoryDirectoryURL ?? runtimeDirectoryURL,
        sharedContainerURL: runtimeDirectoryURL,
        textReplacer: textReplacer,
        specialCandidateProviders: nil,
        zenzaiMode: zenzaiEnabled ? .on(
            weight: zenzaiWeightURL,
            inferenceLimit: 1,
            requestRichCandidates: requestRichCandidates,
            personalizationMode: nil,
            versionDependentMode: .v3(
                .init(
                    profile: profile,
                    leftSideContext: context,
                    rightSideContext: rightContext.isEmpty ? nil : rightContext
                )
            )
        ) : .off,
        experimentalKeyboardTypoCorrection: experimentalKeyboardTypoCorrection,
        metadata: .init(versionString: "Azookey for Windows")
    )
}

private struct AppSettings: Decodable {
    let zenzai: ZenzaiSettings?
    let learning: LearningSettings?
    let user_dictionary: UserDictionarySettings?
    let romaji_table: RomajiTableSettings?
    let general: GeneralSettings?
}

struct GeneralSettings: Decodable {
    let jev_conversion: Bool?
    let experimental_typo_correction: Bool?
    let experimental_mixed_input: Bool?
    let english_dictionary: Bool?
    let katakana_english_dictionary: Bool?

    var bundledDictionaries: BundledDictionaryMode {
        .init(english: english_dictionary ?? true, katakana: katakana_english_dictionary ?? true)
    }
}

private struct LearningSettings: Decodable {
    let mode: String?
}

private struct ZenzaiSettings: Decodable {
    let enable: Bool?
    let profile: String?
    let backend: String?
}

private struct UserDictionarySettings: Decodable {
    let entries: [UserDictionaryEntry]?
}

private struct UserDictionaryEntry: Decodable {
    let reading: String
    let word: String
}

private struct RomajiTableSettings: Decodable {
    let rows: [RomajiTableRow]?
}

enum RomajiInputStyleSelection: Equatable {
    case roman2kana
    case custom
}

private func normalizeReading(_ reading: String) -> String {
    reading.applyingTransform(.hiraganaToKatakana, reverse: false) ?? reading
}

func resolveRomajiInputStyleSelection(
    rows: [RomajiTableRow]?
) -> RomajiInputStyleSelection {
    guard let rows, buildCustomRomajiTableContent(rows: rows) != nil else {
        return .roman2kana
    }

    return .custom
}

func effectiveZenzaiEnabledForCandidates(
    isConfigured: Bool,
    inputCount: Int,
    hiraganaCount: Int
) -> Bool {
    isConfigured
        && inputCount >= minInputCountForZenzaiCandidates
        && hiraganaCount >= minHiraganaCountForZenzaiCandidates
}

func effectiveZenzaiRuntimeEnabled(
    isConfigured: Bool,
    backend: String?,
    cpuBackendSupported: Bool
) -> Bool {
    guard isConfigured else {
        return false
    }

    let normalizedBackend = normalizedZenzaiBackend(backend)

    if normalizedBackend.isEmpty || normalizedBackend == "cpu" {
        return cpuBackendSupported
    }

    return true
}

@MainActor private func cpuZenzaiBackendSupportedFromEnvironment() -> Bool {
    if let cachedCpuZenzaiBackendSupported {
        return cachedCpuZenzaiBackendSupported
    }
    let supported = ProcessInfo.processInfo.environment["AZOOKEY_ZENZAI_CPU_SUPPORTED"] != "0"
    cachedCpuZenzaiBackendSupported = supported
    return supported
}

@MainActor private func setRoman2KanaInputStyle() {
    currentInputStyle = .roman2kana
    currentRomajiInputTable = .defaultRomanToKana
    currentPendingRomajiConsonantPrefixes = defaultPendingRomajiConsonantPrefixes
    customRomajiTableEnabled = false
}

@MainActor func setCustomRomajiInputStyle(rows: [RomajiTableRow]?) {
    guard let rows, let content = buildCustomRomajiTableContent(rows: rows) else {
        setRoman2KanaInputStyle()
        return
    }

    let runtimeDirectoryURL = converterRuntimeDirectoryURL()
    let fileURL = runtimeDirectoryURL
        .appendingPathComponent("azookey-romaji-\(UUID().uuidString).tsv")

    do {
        try FileManager.default.createDirectory(
            at: runtimeDirectoryURL,
            withIntermediateDirectories: true
        )
        try content.write(to: fileURL, atomically: true, encoding: .utf8)
        defer {
            try? FileManager.default.removeItem(at: fileURL)
        }
        let tableName = "azookey-windows-custom-romaji"
        let table = try InputStyleManager.loadTable(from: fileURL)
        currentRomajiInputTable = table
        currentPendingRomajiConsonantPrefixes = buildPendingRomajiConsonantPrefixes(from: rows)
        InputStyleManager.registerInputStyle(table: table, for: tableName)
        currentInputStyle = .mapped(id: .tableName(tableName))
        customRomajiTableEnabled = true
        // This registry ID is stable across saves, but eligibility/edge caches
        // and editing aliases belong to the table contents, not just its ID.
        mixedInputConversionCache = nil
    } catch {
        serverLog("ERROR", "Failed to apply custom romaji table: \(error)")
        setRoman2KanaInputStyle()
    }
}

@MainActor private func applyRomajiInputStyle(
    rows: [RomajiTableRow]?
) {
    switch resolveRomajiInputStyleSelection(
        rows: rows
    ) {
    case .roman2kana:
        setRoman2KanaInputStyle()
    case .custom:
        setCustomRomajiInputStyle(rows: rows)
    }
}

@MainActor func getOptions(context: String = "") -> ConvertRequestOptions {
    getOptions(
        context: context,
        zenzaiEnabled: effectiveZenzaiRuntimeEnabled(
            isConfigured: (config["enable"] as? Bool) ?? false,
            backend: config["backend"] as? String,
            cpuBackendSupported: cpuZenzaiBackendSupportedFromEnvironment()
        )
    )
}

@MainActor func currentEmojiTextReplacer() -> TextReplacer {
    emojiTextReplacerCache.value(
        for: execURL.appendingPathComponent("EmojiDictionary")
            .appendingPathComponent("emoji_all_E15.1.txt")
    )
}

@MainActor func getOptions(
    context: String = "",
    rightContext: String? = nil,
    zenzaiEnabled: Bool,
    requestRichCandidates: Bool = true
) -> ConvertRequestOptions {
    configureEngineRuntime()
    var options = makeConvertRequestOptions(
        context: context,
        rightContext: (config["rightContextSupported"] as? Bool) == true
            ? (rightContext ?? (config["rightContext"] as? String) ?? "") : "",
        zenzaiEnabled: zenzaiEnabled,
        requestRichCandidates: requestRichCandidates,
        runtimeDirectoryURL: converterRuntimeDirectoryURL(),
        textReplacer: currentEmojiTextReplacer(),
        zenzaiWeightURL: currentZenzaiModelURL(),
        profile: (config["profile"] as? String) ?? "",
        learningType: currentLearningType,
        learningMemoryDirectoryURL: currentLearningMemoryDirectoryURL,
        experimentalKeyboardTypoCorrection:
            (config["experimentalTypoCorrection"] as? Bool) ?? false
    )
    // The engine's English unknown-word nodes copy the original literal span
    // as one word. This also covers fragments left by explicit clause edits.
    if config["experimentalMixedInput"] as? Bool == true,
       composingText.input.contains(where: { isMixedInputLiteralStyle($0.inputStyle) }) {
        options.keyboardLanguage = .en_US
    }
    return options
}

@MainActor func currentRuntimeZenzaiEnabled() -> Bool {
    effectiveZenzaiRuntimeEnabled(
        isConfigured: (config["enable"] as? Bool) ?? false,
        backend: config["backend"] as? String,
        cpuBackendSupported: cpuZenzaiBackendSupportedFromEnvironment()
    )
}

@MainActor func currentZenzaiModelURL() -> URL {
    execURL.appendingPathComponent((config["modelFilename"] as? String) ?? "zenz.gguf")
}

@MainActor func selectZenzaiModel() {
    let filename = "zenz-v3.2-small.gguf"
    let supported = FileManager.default.fileExists(atPath: execURL.appendingPathComponent(filename).path)
    config["modelFilename"] = supported ? filename : "zenz.gguf"
    config["rightContextSupported"] = supported
}

struct ZenzaiDiagnosticSnapshot {
    let configuredEnabled: Bool
    let backend: String
    let normalizedBackend: String
    let profileLength: Int
    let cpuBackendSupported: Bool
    let runtimeEnabled: Bool
}

@MainActor func zenzaiDiagnosticSnapshot() -> ZenzaiDiagnosticSnapshot {
    let configuredEnabled = (config["enable"] as? Bool) ?? false
    let backend = (config["backend"] as? String) ?? "cpu"
    let profile = (config["profile"] as? String) ?? ""
    let cpuBackendSupported = cpuZenzaiBackendSupportedFromEnvironment()
    return ZenzaiDiagnosticSnapshot(
        configuredEnabled: configuredEnabled,
        backend: backend,
        normalizedBackend: normalizedZenzaiBackend(backend),
        profileLength: profile.count,
        cpuBackendSupported: cpuBackendSupported,
        runtimeEnabled: effectiveZenzaiRuntimeEnabled(
            isConfigured: configuredEnabled,
            backend: backend,
            cpuBackendSupported: cpuBackendSupported
        )
    )
}

private func sanitizeDiagnosticField(_ value: String, maxLength: Int = 80) -> String {
    let text = String(value.map { character -> Character in
        switch character {
        case "\t", "\r", "\n", ";":
            return " "
        default:
            return character
        }
    })
    if text.count <= maxLength {
        return text
    }
    return String(text.prefix(maxLength))
}

@MainActor func zenzaiDiagnosticDetails(
    snapshot: ZenzaiDiagnosticSnapshot,
    contextLength: Int,
    inputCount: Int,
    hiraganaLength: Int,
    previewHiraganaLength: Int? = nil,
    useZenzai: Bool,
    syntheticEndOfText: Bool? = nil
) -> String {
    hotPathDiagnostics.zenzaiDiagnosticDetailsBuildCount += 1
    var fields = [
        "configured_zenzai=\(snapshot.configuredEnabled)",
        "runtime_zenzai=\(snapshot.runtimeEnabled)",
        "use_zenzai=\(useZenzai)",
        "backend=\(sanitizeDiagnosticField(snapshot.normalizedBackend))",
        "backend_raw=\(sanitizeDiagnosticField(snapshot.backend))",
        "cpu_backend_supported=\(snapshot.cpuBackendSupported)",
        "profile_len=\(snapshot.profileLength)",
        "context_len=\(contextLength)",
        "input_count=\(inputCount)",
        "hiragana_len=\(hiraganaLength)",
    ]
    if let previewHiraganaLength {
        fields.append("preview_hiragana_len=\(previewHiraganaLength)")
    }
    if let syntheticEndOfText {
        fields.append("synthetic_end_of_text=\(syntheticEndOfText)")
    }
    return fields.joined(separator: ";")
}

@_silgen_name("LoadConfig")
@MainActor public func load_config() {
    lastConfigApplySucceeded = applyLoadedConfig()
}

@MainActor var lastConfigApplySucceeded = true

@_silgen_name("GetConfigApplyStatus")
@MainActor public func get_config_apply_status() -> Int32 {
    dictionaryModelPreparationInFlight ? 2 : (lastConfigApplySucceeded ? 1 : 0)
}

@MainActor private func applyLoadedConfig() -> Bool {
    invalidateCachedEnvironment()
    let loadedSettingsPath = settingsPath()
    var loadedSettings: AppSettings?
    var settingsLoadError: Error?
    do {
        let settings = try readAppSettings(at: loadedSettingsPath)
        loadedSettings = settings
    } catch {
        settingsLoadError = error
    }
    let missingSettings = (settingsLoadError as? CocoaError)?.code == .fileReadNoSuchFile
    guard settingsLoadError == nil || missingSettings else {
        // Never turn a failed read into a successful asynchronous defaults job.
        // Preserve the active configuration, input and any last valid pending
        // choice before touching globals or queuing replacement resources.
        serverLog("ERROR", "LoadConfig: settings could not be read: \(settingsLoadError!)")
        return false
    }
    // Persist any debounced learning selection overrides before switching config or directories.
    learningSelectionOverridesWriter.flush()
    invalidatePendingConsonantPrefixCache(bumpGeneration: true)
    // Resource contents are immutable between explicit reloads.
    emojiTextReplacerCache.invalidate()
    _ = currentEmojiTextReplacer()

    serverLog("INFO", "LoadConfig: start")
    let previousZenzaiEnabled = (config["enable"] as? Bool) ?? false
    let previousProfile = (config["profile"] as? String) ?? ""
    let previousBackend = (config["backend"] as? String) ?? "cpu"
    let previousModel = currentZenzaiModelURL()
    let previousExperimentalTypoCorrection =
        (config["experimentalTypoCorrection"] as? Bool) ?? false
    let previousMixedInput = (config["experimentalMixedInput"] as? Bool) ?? false
    let previousEffectiveZenzaiEnabled = effectiveZenzaiRuntimeEnabled(
        isConfigured: previousZenzaiEnabled,
        backend: previousBackend,
        cpuBackendSupported: cpuZenzaiBackendSupportedFromEnvironment()
    )
    let previousUsedCustomRomajiTable = customRomajiTableEnabled
    let previousLearningType = currentLearningType
    let previousLearningMemoryDirectoryURL = currentLearningMemoryDirectoryURL
    var dynamicUserDictionary: [DicdataElement] = []

    config["enable"] = false
    config["profile"] = ""
    config["backend"] = "cpu"
    // The explicit v3.2 asset may coexist with legacy zenz.gguf. Resolve only
    // on config reload; no filesystem access is added to the key path. Legacy
    // assets never receive the v3.2-only right-context tag.
    selectZenzaiModel()
    config["experimentalTypoCorrection"] = false
    config["experimentalMixedInput"] = false
    config["englishDictionary"] = true
    config["katakanaEnglishDictionary"] = true
    setRoman2KanaInputStyle()
    currentLearningType = .inputAndOutput
    currentLearningMemoryDirectoryURL = learningMemoryDirectoryURL(settingsPath: loadedSettingsPath)

    if let settings = loadedSettings {
        serverLog("INFO", "LoadConfig: reading settingsPath=\(loadedSettingsPath.path)")

        if let zenzai = settings.zenzai {
            if let enableValue = zenzai.enable {
                config["enable"] = enableValue
            }

            if let profileValue = zenzai.profile {
                config["profile"] = profileValue
            }

            if let backendValue = zenzai.backend {
                config["backend"] = backendValue
            }
        }

        // Jev uses only ordinary KKC, including warmup and clause navigation.
        if settings.general?.jev_conversion == true {
            config["enable"] = false
        }

        applyRomajiInputStyle(rows: settings.romaji_table?.rows)
        currentLearningType = learningType(for: settings.learning?.mode)
        config["experimentalTypoCorrection"] =
            settings.general?.experimental_typo_correction ?? false
        config["experimentalMixedInput"] = settings.general?.experimental_mixed_input ?? false
        config["englishDictionary"] = settings.general?.english_dictionary ?? true
        config["katakanaEnglishDictionary"] = settings.general?.katakana_english_dictionary ?? true

        let sourceEntries = settings.user_dictionary?.entries ?? []
        var seen: Set<String> = []
        var priorityRank = 0
        for entry in sourceEntries {
            if dynamicUserDictionary.count >= maxUserDictionaryEntryCount {
                break
            }

            let reading = entry.reading.trimmingCharacters(in: .whitespacesAndNewlines)
            let word = entry.word.trimmingCharacters(in: .whitespacesAndNewlines)
            if reading.isEmpty || word.isEmpty {
                continue
            }

            let normalizedReading = normalizeReading(reading)
            let key = normalizedReading + "\u{0}" + word
            if seen.contains(key) {
                continue
            }
            seen.insert(key)

            let priorityAdjustedValue = PValue(-5 - Float(priorityRank) * 0.01)
            dynamicUserDictionary.append(
                DicdataElement(
                    word: word,
                    ruby: normalizedReading,
                    cid: CIDData.固有名詞.cid,
                    mid: MIDData.一般.mid,
                    value: priorityAdjustedValue
                )
            )
            priorityRank += 1
        }

        if sourceEntries.count > maxUserDictionaryEntryCount {
            serverLog("WARN", "User dictionary entries are truncated to \(maxUserDictionaryEntryCount).")
        }
    } else if let settingsLoadError {
        serverLog("ERROR", "Failed to read settings: \(settingsLoadError)")
    } else {
        serverLog("WARN", "LoadConfig: APPDATA is not set. Using defaults.")
    }

    let currentZenzaiEnabled = (config["enable"] as? Bool) ?? false
    let currentProfile = (config["profile"] as? String) ?? ""
    let currentBackend = (config["backend"] as? String) ?? "cpu"
    let currentExperimentalTypoCorrection =
        (config["experimentalTypoCorrection"] as? Bool) ?? false
    let currentEffectiveZenzaiEnabled = effectiveZenzaiRuntimeEnabled(
        isConfigured: currentZenzaiEnabled,
        backend: currentBackend,
        cpuBackendSupported: cpuZenzaiBackendSupportedFromEnvironment()
    )
    let currentUsedCustomRomajiTable = customRomajiTableEnabled
    let backendChanged = normalizedZenzaiBackend(previousBackend) != normalizedZenzaiBackend(currentBackend)
    if previousEffectiveZenzaiEnabled != currentEffectiveZenzaiEnabled
        || previousProfile != currentProfile
        || backendChanged
        || previousModel != currentZenzaiModelURL()
        || previousUsedCustomRomajiTable != currentUsedCustomRomajiTable
        || previousExperimentalTypoCorrection != currentExperimentalTypoCorrection
        || previousMixedInput != ((config["experimentalMixedInput"] as? Bool) ?? false)
    {
        converter.stopComposition()
        composingText = ComposingText()
        composingTextSnapshots.removeAll()
        clearLearningCandidateCache()
    }
    if previousLearningType != currentLearningType
        || previousLearningMemoryDirectoryURL != currentLearningMemoryDirectoryURL
    {
        clearLearningCandidateCache()
    }
    let conversionDictionary = makeConversionDictionaryEntries(userEntries: dynamicUserDictionary,
        experimentalTypoCorrectionEnabled: currentExperimentalTypoCorrection)
    let previousModelReady = converter.zenzStatus == "load \(currentZenzaiModelURL().absoluteString)"
    let dictionariesApplied = configureBundledDictionaries(
        mode: .init(english: config["englishDictionary"] as? Bool ?? true,
                    katakana: config["katakanaEnglishDictionary"] as? Bool ?? true),
        force: backendChanged, userEntries: dynamicUserDictionary, conversionEntries: conversionDictionary,
        warmupOptions: bundledDictionaryConfigurationInitialized && currentEffectiveZenzaiEnabled && previousModelReady && !backendChanged
            ? getOptions(zenzaiEnabled: true, requestRichCandidates: serverRuntimeRequestRichCandidates) : nil,
        prepareAsynchronously: bundledDictionaryConfigurationInitialized && !backendChanged)
    converter.importDynamicUserDictionary(conversionDictionary)
    reconversionDictionary.replaceUserEntries(dynamicUserDictionary)
    prepareMixedInputConversion(reset: previousMixedInput != ((config["experimentalMixedInput"] as? Bool) ?? false)
        || previousUsedCustomRomajiTable != currentUsedCustomRomajiTable)
    if dictionariesApplied {
        ensureLearningMemoryDirectoryIfNeeded()
        loadLearningSelectionOverrides()
    }

    serverLog(
        "INFO",
        "LoadConfig: completed enable=\(currentZenzaiEnabled) backend=\(currentBackend) effectiveEnable=\(currentEffectiveZenzaiEnabled) customRomaji=\(currentUsedCustomRomajiTable) learningType=\(currentLearningType) experimentalTypoCorrection=\(currentExperimentalTypoCorrection)"
    )
    return dictionariesApplied
}

@_silgen_name("Initialize")
@MainActor public func initialize(
    path: UnsafePointer<CChar>,
    use_zenzai: Bool
) {
    let path = String(cString: path)
    invalidateCachedEnvironment()
    invalidatePendingConsonantPrefixCache(bumpGeneration: true)
    serverLog("INFO", "Initialize: start path=\(path) use_zenzai=\(use_zenzai)")
    execURL = URL(filePath: path)
    converterDictionaryURL = execURL.appendingPathComponent("Dictionary")
    converterBaseDictionaryURL = converterDictionaryURL
    converterPreloadDictionary = true
    composingText = ComposingText()
    composingTextSnapshots.removeAll()
    config["context"] = ""
    config["rightContext"] = ""
    bundledDictionaryConfigurationInitialized = false
    pendingBundledDictionaryConfiguration = nil
    ensureConverterRuntimeDirectory()
    clearLearningCandidateCache()

    load_config()
    guard lastConfigApplySucceeded else {
        serverLog("ERROR", "Initialize: dictionary/config preparation failed; engine is not ready")
        return
    }

    let diagnosticSnapshot = zenzaiDiagnosticSnapshot()
    composingText = makeWarmupComposingText(
        zenzaiRuntimeEnabled: diagnosticSnapshot.runtimeEnabled
    )
    let useZenzaiForWarmup = effectiveZenzaiEnabledForCandidates(
        isConfigured: diagnosticSnapshot.runtimeEnabled,
        inputCount: composingText.input.count,
        hiraganaCount: composingText.convertTarget.count
    )
    let diagnosticDetails = zenzaiDiagnosticDetails(
        snapshot: diagnosticSnapshot,
        contextLength: 0,
        inputCount: composingText.input.count,
        hiraganaLength: composingText.convertTarget.count,
        useZenzai: useZenzaiForWarmup
    )
    let options = getOptions(
        zenzaiEnabled: useZenzaiForWarmup,
        requestRichCandidates: serverRuntimeRequestRichCandidates
    )
    crashTrace(operation: "Initialize", stage: "requestCandidates", state: "begin", details: diagnosticDetails)
    serverLog("DEBUG", "Initialize: requestCandidates begin \(diagnosticDetails)", flush: true)
    let converted = converter.requestCandidates(
        composingText,
        options: options
    )
    crashTrace(
        operation: "Initialize",
        stage: "requestCandidates",
        state: "completed",
        details: "candidate_count=\(converted.mainResults.count);\(diagnosticDetails)"
    )
    serverLog("DEBUG", "Initialize: requestCandidates returned candidateCount=\(converted.mainResults.count) \(diagnosticDetails)")
    composingText = ComposingText()
    composingTextSnapshots.removeAll()
    serverLog(
        "INFO",
        "Initialize: completed inputStyle=\(String(describing: currentInputStyle)) warmupUseZenzai=\(useZenzaiForWarmup) \(diagnosticDetails)"
    )
}
