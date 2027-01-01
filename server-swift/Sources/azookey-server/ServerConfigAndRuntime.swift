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


@MainActor private func invalidateCachedEnvironment() {
    serverState.cachedConverterRuntimeDirectoryURL = nil
    serverState.cachedCpuZenzaiBackendSupported = nil
}

@MainActor func converterRuntimeDirectoryURL() -> URL {
    if let cached = serverState.cachedConverterRuntimeDirectoryURL {
        return cached
    }
    let resolved = engineRuntimeDirectoryURL(
        appDataPath: ProcessInfo.processInfo.environment["APPDATA"],
        temporaryDirectoryURL: FileManager.default.temporaryDirectory
    )
    serverState.cachedConverterRuntimeDirectoryURL = resolved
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
    return zenzaiEnabled && (normalizedBackend == "cuda" || normalizedBackend == "vulkan")
}

// Last configuration dispatched to the SDK, not a detected offload result.

@MainActor func configureEngineRuntime() {
    let shouldOffloadToGpu = shouldOffloadZenzaiToGpu(
        zenzaiEnabled: currentRuntimeZenzaiEnabled(),
        backend: serverState.config["backend"] as? String
    )
    let layers: Int32 = shouldOffloadToGpu && serverState.config["customModelURL"] is URL ? Int32.max : 0
    if serverState.hasConfiguredEngineRuntimeGpuLayerCount && serverState.engineRuntimeGpuLayerCount == layers {
        return
    }
    KanaKanjiConverterEngineRuntime.configure(gpuLayerCount: layers)
    serverState.engineRuntimeGpuLayerCount = layers
    serverState.hasConfiguredEngineRuntimeGpuLayerCount = true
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
    let model: String?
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
    if let cached = serverState.cachedCpuZenzaiBackendSupported {
        return cached
    }
    let supported = ProcessInfo.processInfo.environment["AZOOKEY_ZENZAI_CPU_SUPPORTED"] != "0"
    serverState.cachedCpuZenzaiBackendSupported = supported
    return supported
}

@MainActor private func setRoman2KanaInputStyle() {
    serverState.currentInputStyle = .roman2kana
    serverState.currentRomajiInputTable = .defaultRomanToKana
    serverState.currentPendingRomajiConsonantPrefixes = defaultPendingRomajiConsonantPrefixes
    serverState.customRomajiTableEnabled = false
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
        serverState.currentRomajiInputTable = table
        serverState.currentPendingRomajiConsonantPrefixes = buildPendingRomajiConsonantPrefixes(from: rows)
        InputStyleManager.registerInputStyle(table: table, for: tableName)
        serverState.currentInputStyle = .mapped(id: .tableName(tableName))
        serverState.customRomajiTableEnabled = true
        // This registry ID is stable across saves, but eligibility/edge caches
        // and editing aliases belong to the table contents, not just its ID.
        serverState.mixedInputConversionCache = nil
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
            isConfigured: (serverState.config["enable"] as? Bool) ?? false,
            backend: serverState.config["backend"] as? String,
            cpuBackendSupported: cpuZenzaiBackendSupportedFromEnvironment()
        )
    )
}

@MainActor func currentEmojiTextReplacer() -> TextReplacer {
    serverState.emojiTextReplacerCache.value(
        for: serverState.execURL.appendingPathComponent("EmojiDictionary")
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
        rightContext: (serverState.config["rightContextSupported"] as? Bool) == true
            ? (rightContext ?? (serverState.config["rightContext"] as? String) ?? "") : "",
        zenzaiEnabled: zenzaiEnabled,
        requestRichCandidates: requestRichCandidates,
        runtimeDirectoryURL: converterRuntimeDirectoryURL(),
        textReplacer: currentEmojiTextReplacer(),
        zenzaiWeightURL: currentZenzaiModelURL(),
        profile: (serverState.config["profile"] as? String) ?? "",
        learningType: serverState.currentLearningType,
        learningMemoryDirectoryURL: serverState.currentLearningMemoryDirectoryURL,
        experimentalKeyboardTypoCorrection:
            (serverState.config["experimentalTypoCorrection"] as? Bool) ?? false
    )
    // The engine's English unknown-word nodes copy the original literal span
    // as one word. This also covers fragments left by explicit clause edits.
    if serverState.config["experimentalMixedInput"] as? Bool == true,
       serverState.composingText.input.contains(where: { isMixedInputLiteralStyle($0.inputStyle) }) {
        options.keyboardLanguage = .en_US
    }
    return options
}

@MainActor func currentRuntimeZenzaiEnabled() -> Bool {
    effectiveZenzaiRuntimeEnabled(
        isConfigured: (serverState.config["enable"] as? Bool) ?? false,
        backend: serverState.config["backend"] as? String,
        cpuBackendSupported: cpuZenzaiBackendSupportedFromEnvironment()
    )
}

@MainActor func currentZenzaiModelURL() -> URL {
    (serverState.config["customModelURL"] as? URL) ?? serverState.execURL.appendingPathComponent("zenz.gguf")
}

@MainActor func selectZenzaiModel(verifiedModel: URL? = nil) {
    let backend = normalizedZenzaiBackend(serverState.config["backend"] as? String)
    let isV32 = verifiedModel?.lastPathComponent == "zenz-v3.2-small.gguf"
    let isGpuBackend = backend == "cuda" || backend == "vulkan"
    serverState.config["customModelURL"] = isV32 ? verifiedModel : nil
    serverState.config["rightContextSupported"] = isV32
    if !isV32 || !isGpuBackend {
        serverState.config["backend"] = "cpu"
    }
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
    let configuredEnabled = (serverState.config["enable"] as? Bool) ?? false
    let backend = (serverState.config["backend"] as? String) ?? "cpu"
    let profile = (serverState.config["profile"] as? String) ?? ""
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
        "zenz_engine=\(sanitizeDiagnosticField(KanaKanjiConverterEngineRuntime.activeZenzBackendDiagnostics.engine))",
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
    serverState.lastConfigApplySucceeded = applyLoadedConfig(at: settingsPath(), startingUp: false)
}


@_silgen_name("GetConfigApplyStatus")
@MainActor public func get_config_apply_status() -> Int32 {
    dictionaryModelPreparationInFlight ? 2 : (serverState.lastConfigApplySucceeded ? 1 : 0)
}

@MainActor func applyLoadedConfig(at loadedSettingsPath: URL, startingUp: Bool) -> Bool {
    invalidateCachedEnvironment()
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
    guard serverState.converter.flushLearningWrites() else {
        serverLog("ERROR", "LoadConfig: retaining current settings until learning data can be saved")
        return false
    }
    learningSelectionOverridesWriter.flush()
    invalidatePendingConsonantPrefixCache(bumpGeneration: true)
    // Resource contents are immutable between explicit reloads.
    serverState.emojiTextReplacerCache.invalidate()
    _ = currentEmojiTextReplacer()

    serverLog("INFO", "LoadConfig: start")
    let previousZenzaiEnabled = (serverState.config["enable"] as? Bool) ?? false
    let previousProfile = (serverState.config["profile"] as? String) ?? ""
    let previousBackend = (serverState.config["backend"] as? String) ?? "cpu"
    let previousModel = currentZenzaiModelURL()
    let previousExperimentalTypoCorrection =
        (serverState.config["experimentalTypoCorrection"] as? Bool) ?? false
    let previousMixedInput = (serverState.config["experimentalMixedInput"] as? Bool) ?? false
    let previousEffectiveZenzaiEnabled = effectiveZenzaiRuntimeEnabled(
        isConfigured: previousZenzaiEnabled,
        backend: previousBackend,
        cpuBackendSupported: cpuZenzaiBackendSupportedFromEnvironment()
    )
    let previousUsedCustomRomajiTable = serverState.customRomajiTableEnabled
    let previousLearningType = serverState.currentLearningType
    let previousLearningMemoryDirectoryURL = serverState.currentLearningMemoryDirectoryURL
    var dynamicUserDictionary: [DicdataElement] = []

    serverState.config["enable"] = false
    serverState.config["profile"] = ""
    let modelRejected = (serverState.config["runtimeModelRejected"] as? Bool) == true
    // The launcher binds the runtime DLL directory for this process. Ordinary
    // settings reloads must not switch it, including after a failed restart.
    if startingUp {
        let env = ProcessInfo.processInfo.environment
        serverState.config["backend"] = modelRejected ? "cpu" : (env["AZOOKEY_RUNTIME_BACKEND"] ?? "cpu")
        let startupModel = modelRejected ? nil : env["AZOOKEY_RUNTIME_MODEL"].map { URL(fileURLWithPath: $0) }
        selectZenzaiModel(verifiedModel: startupModel)
    }
    serverState.config["experimentalTypoCorrection"] = false
    serverState.config["experimentalMixedInput"] = false
    serverState.config["englishDictionary"] = true
    serverState.config["katakanaEnglishDictionary"] = true
    setRoman2KanaInputStyle()
    serverState.currentLearningType = .inputAndOutput
    serverState.currentLearningMemoryDirectoryURL = learningMemoryDirectoryURL(settingsPath: loadedSettingsPath)

    if let settings = loadedSettings {
        serverLog("INFO", "LoadConfig: reading settingsPath=\(loadedSettingsPath.path)")

        if let zenzai = settings.zenzai {
            if let enableValue = zenzai.enable {
                serverState.config["enable"] = enableValue && !modelRejected
            }

            if let profileValue = zenzai.profile {
                serverState.config["profile"] = profileValue
            }
        }

        // Jev uses only ordinary KKC, including warmup and clause navigation.
        if settings.general?.jev_conversion == true {
            serverState.config["enable"] = false
        }

        applyRomajiInputStyle(rows: settings.romaji_table?.rows)
        serverState.currentLearningType = learningType(for: settings.learning?.mode)
        serverState.config["experimentalTypoCorrection"] =
            settings.general?.experimental_typo_correction ?? false
        serverState.config["experimentalMixedInput"] = settings.general?.experimental_mixed_input ?? false
        serverState.config["englishDictionary"] = settings.general?.english_dictionary ?? true
        serverState.config["katakanaEnglishDictionary"] = settings.general?.katakana_english_dictionary ?? true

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

            let normalizedReading = hiraganaToKatakana(reading.precomposedStringWithCanonicalMapping)
            let key = normalizedReading + "\u{0}" + word
            if seen.contains(key) {
                continue
            }
            seen.insert(key)

            // Preserve the original 50 scores without penalizing the tail of imported dictionaries.
            let priorityAdjustedValue = PValue(-5 - Float(min(priorityRank, 49)) * 0.01)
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

    let currentZenzaiEnabled = (serverState.config["enable"] as? Bool) ?? false
    let currentProfile = (serverState.config["profile"] as? String) ?? ""
    let currentBackend = (serverState.config["backend"] as? String) ?? "cpu"
    let currentExperimentalTypoCorrection =
        (serverState.config["experimentalTypoCorrection"] as? Bool) ?? false
    let currentEffectiveZenzaiEnabled = effectiveZenzaiRuntimeEnabled(
        isConfigured: currentZenzaiEnabled,
        backend: currentBackend,
        cpuBackendSupported: cpuZenzaiBackendSupportedFromEnvironment()
    )
    let currentUsedCustomRomajiTable = serverState.customRomajiTableEnabled
    let backendChanged = normalizedZenzaiBackend(previousBackend) != normalizedZenzaiBackend(currentBackend)
    if previousEffectiveZenzaiEnabled != currentEffectiveZenzaiEnabled
        || previousProfile != currentProfile
        || backendChanged
        || previousModel != currentZenzaiModelURL()
        || previousUsedCustomRomajiTable != currentUsedCustomRomajiTable
        || previousExperimentalTypoCorrection != currentExperimentalTypoCorrection
        || previousMixedInput != ((serverState.config["experimentalMixedInput"] as? Bool) ?? false)
    {
        serverState.converter.stopComposition()
        serverState.composingText = ComposingText()
        serverState.composingTextSnapshots.removeAll()
        clearLearningCandidateCache()
    }
    if previousLearningType != serverState.currentLearningType
        || previousLearningMemoryDirectoryURL != serverState.currentLearningMemoryDirectoryURL
    {
        clearLearningCandidateCache()
    }
    let conversionDictionary = makeConversionDictionaryEntries(userEntries: dynamicUserDictionary,
        experimentalTypoCorrectionEnabled: currentExperimentalTypoCorrection)
    let previousModelReady = serverState.converter.zenzStatus == "load \(currentZenzaiModelURL().absoluteString)"
    let dictionariesApplied = configureBundledDictionaries(
        mode: .init(english: serverState.config["englishDictionary"] as? Bool ?? true,
                    katakana: serverState.config["katakanaEnglishDictionary"] as? Bool ?? true),
        force: backendChanged, userEntries: dynamicUserDictionary, conversionEntries: conversionDictionary,
        warmupOptions: serverState.bundledDictionaryConfigurationInitialized && currentEffectiveZenzaiEnabled && previousModelReady && !backendChanged
            ? getOptions(zenzaiEnabled: true, requestRichCandidates: serverRuntimeRequestRichCandidates) : nil,
        prepareAsynchronously: serverState.bundledDictionaryConfigurationInitialized && !backendChanged)
    serverState.converter.importDynamicUserDictionary(conversionDictionary)
    serverState.reconversionDictionary.replaceUserEntries(dynamicUserDictionary)
    prepareMixedInputConversion(reset: previousMixedInput != ((serverState.config["experimentalMixedInput"] as? Bool) ?? false)
        || previousUsedCustomRomajiTable != currentUsedCustomRomajiTable)
    if dictionariesApplied {
        ensureLearningMemoryDirectoryIfNeeded()
        loadLearningSelectionOverrides()
    }

    serverLog(
        "INFO",
        "LoadConfig: completed enable=\(currentZenzaiEnabled) backend=\(currentBackend) effectiveEnable=\(currentEffectiveZenzaiEnabled) customRomaji=\(currentUsedCustomRomajiTable) learningType=\(serverState.currentLearningType) experimentalTypoCorrection=\(currentExperimentalTypoCorrection)"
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
    serverState.config["runtimeModelRejected"] = !use_zenzai
    serverState.execURL = URL(filePath: path)
    serverState.converterDictionaryURL = serverState.execURL.appendingPathComponent("Dictionary")
    serverState.converterBaseDictionaryURL = serverState.converterDictionaryURL
    serverState.converterPreloadDictionary = true
    serverState.composingText = ComposingText()
    serverState.composingTextSnapshots.removeAll()
    serverState.config["context"] = ""
    serverState.config["rightContext"] = ""
    serverState.bundledDictionaryConfigurationInitialized = false
    serverState.pendingBundledDictionaryConfiguration = nil
    ensureConverterRuntimeDirectory()
    clearLearningCandidateCache()

    serverState.lastConfigApplySucceeded = applyLoadedConfig(at: settingsPath(), startingUp: true)
    guard serverState.lastConfigApplySucceeded else {
        serverLog("ERROR", "Initialize: dictionary/config preparation failed; engine is not ready")
        return
    }

    let diagnosticSnapshot = zenzaiDiagnosticSnapshot()
    serverState.composingText = makeWarmupComposingText(
        zenzaiRuntimeEnabled: diagnosticSnapshot.runtimeEnabled
    )
    let useZenzaiForWarmup = effectiveZenzaiEnabledForCandidates(
        isConfigured: diagnosticSnapshot.runtimeEnabled,
        inputCount: serverState.composingText.input.count,
        hiraganaCount: serverState.composingText.convertTarget.count
    )
    let diagnosticDetails = zenzaiDiagnosticDetails(
        snapshot: diagnosticSnapshot,
        contextLength: 0,
        inputCount: serverState.composingText.input.count,
        hiraganaLength: serverState.composingText.convertTarget.count,
        useZenzai: useZenzaiForWarmup
    )
    let options = getOptions(
        zenzaiEnabled: useZenzaiForWarmup,
        requestRichCandidates: serverRuntimeRequestRichCandidates
    )
    crashTrace(operation: "Initialize", stage: "requestCandidates", state: "begin", details: diagnosticDetails)
    serverLog("DEBUG", "Initialize: requestCandidates begin \(diagnosticDetails)", flush: true)
    let converted = serverState.converter.requestCandidates(
        serverState.composingText,
        options: options
    )
    crashTrace(
        operation: "Initialize",
        stage: "requestCandidates",
        state: "completed",
        details: "candidate_count=\(converted.mainResults.count);\(diagnosticDetails)"
    )
    serverLog("DEBUG", "Initialize: requestCandidates returned candidateCount=\(converted.mainResults.count) \(diagnosticDetails)")
    serverState.composingText = ComposingText()
    serverState.composingTextSnapshots.removeAll()
    serverLog(
        "INFO",
        "Initialize: completed inputStyle=\(String(describing: serverState.currentInputStyle)) warmupUseZenzai=\(useZenzaiForWarmup) \(diagnosticDetails)"
    )
}
