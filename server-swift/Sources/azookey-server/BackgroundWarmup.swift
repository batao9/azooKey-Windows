import Foundation
import KanaKanjiConverterModule

@MainActor func makeWarmupComposingText(
    input: String,
    inputStyle: InputStyle
) -> ComposingText {
    var warmupComposingText = ComposingText()
    warmupComposingText.insertAtCursorPosition(input, inputStyle: inputStyle)
    return warmupComposingText
}

@MainActor func makeWarmupComposingText(
    zenzaiRuntimeEnabled: Bool? = nil,
    inputStyle: InputStyle? = nil
) -> ComposingText {
    let selectedInputStyle = inputStyle ?? serverState.currentInputStyle
    let useZenzaiWarmup = zenzaiRuntimeEnabled ?? currentRuntimeZenzaiEnabled()
    guard useZenzaiWarmup else {
        return makeWarmupComposingText(input: "a", inputStyle: selectedInputStyle)
    }

    return makeWarmupComposingText(input: zenzaiWarmupRomanInput, inputStyle: .roman2kana)
}

struct WarmupExecutionSnapshot: Sendable {
    let requestId: UInt64
    let dictionaryURL: URL
    let preloadDictionary: Bool
    let runtimeDirectoryURL: URL
    let textReplacer: TextReplacer
    let zenzaiWeightURL: URL
    let profile: String
    let context: String
    let input: String
    let useZenzai: Bool
    let learningCacheBatchCount: Int
    let learningCacheSlotCount: Int
    let learningCacheProtectedSlotCount: Int
    let diagnosticDetails: String
}

private struct WarmupConverterKey: Equatable {
    let dictionaryURL: URL
    let preloadDictionary: Bool
}

final class BackgroundWarmupRunner: @unchecked Sendable {
    private let lock = NSLock()
    private let queue = DispatchQueue(label: "azookey.server.warmup", qos: .utility)
    private var isRunning = false
    private var converterKey: WarmupConverterKey?
    private var converter: KanaKanjiConverter?

    func schedule(_ snapshot: WarmupExecutionSnapshot) -> Bool {
        lock.lock()
        guard !isRunning else {
            lock.unlock()
            return false
        }
        isRunning = true
        lock.unlock()

        queue.async { [self, snapshot] in
            defer {
                self.lock.lock()
                self.isRunning = false
                self.lock.unlock()
            }
            self.run(snapshot)
        }
        return true
    }

    private func run(_ snapshot: WarmupExecutionSnapshot) {
        var warmupComposingText = ComposingText()
        warmupComposingText.insertAtCursorPosition(
            snapshot.input,
            inputStyle: .direct
        )
        let options = makeConvertRequestOptions(
            context: snapshot.context,
            zenzaiEnabled: snapshot.useZenzai,
            requestRichCandidates: serverRuntimeRequestRichCandidates,
            runtimeDirectoryURL: snapshot.runtimeDirectoryURL,
            textReplacer: snapshot.textReplacer,
            zenzaiWeightURL: snapshot.zenzaiWeightURL,
            profile: snapshot.profile
        )

        crashTrace(
            requestId: snapshot.requestId,
            operation: "Warmup",
            stage: "requestCandidates",
            state: "begin",
            details: snapshot.diagnosticDetails
        )
        serverLog(
            requestId: snapshot.requestId,
            "DEBUG",
            "Warmup: requestCandidates begin \(snapshot.diagnosticDetails)",
            flush: true
        )

        let key = WarmupConverterKey(
            dictionaryURL: snapshot.dictionaryURL,
            preloadDictionary: snapshot.preloadDictionary
        )
        let reusedConverter = converterKey == key && converter != nil
        performanceLog(
            requestId: snapshot.requestId,
            operation: "warmup_resources",
            stage: "before_request_candidates",
            elapsedMs: 0,
            details: "foreground_converter_count=1;background_converter_count=\(converter == nil ? 0 : 1);background_converter_reused=\(reusedConverter);background_preload_dictionary=\(snapshot.preloadDictionary);background_use_zenzai=\(snapshot.useZenzai);learning_cache_batches=\(snapshot.learningCacheBatchCount);learning_cache_slots=\(snapshot.learningCacheSlotCount);learning_cache_protected_slots=\(snapshot.learningCacheProtectedSlotCount)"
        )
        if converterKey != key || converter == nil {
            converter = KanaKanjiConverter(
                dictionaryURL: snapshot.dictionaryURL,
                preloadDictionary: snapshot.preloadDictionary
            )
            converterKey = key
        }

        let requestStart = ProcessInfo.processInfo.systemUptime
        let converted = converter!.requestCandidates(
            warmupComposingText,
            options: options
        )
        let requestMs = Int((ProcessInfo.processInfo.systemUptime - requestStart) * 1000)
        if requestMs >= warmupRequestCandidatesWarningMs {
            serverLog(
                requestId: snapshot.requestId,
                "WARN",
                "Warmup: requestCandidates slow elapsed_ms=\(requestMs);threshold_ms=\(warmupRequestCandidatesWarningMs) \(snapshot.diagnosticDetails)",
                flush: true
            )
        }
        performanceLog(
            requestId: snapshot.requestId,
            operation: "warmup",
            stage: "request_candidates",
            elapsedMs: requestMs,
            details: "candidate_count=\(converted.mainResults.count);foreground_converter_count=1;background_converter_count=1;background_converter_reused=\(reusedConverter);learning_cache_batches=\(snapshot.learningCacheBatchCount);learning_cache_slots=\(snapshot.learningCacheSlotCount);learning_cache_protected_slots=\(snapshot.learningCacheProtectedSlotCount);\(snapshot.diagnosticDetails)"
        )
        crashTrace(
            requestId: snapshot.requestId,
            operation: "Warmup",
            stage: "requestCandidates",
            state: "completed",
            details: "candidate_count=\(converted.mainResults.count);\(snapshot.diagnosticDetails)"
        )
        serverLog(
            requestId: snapshot.requestId,
            "DEBUG",
            "Warmup: requestCandidates returned candidateCount=\(converted.mainResults.count) \(snapshot.diagnosticDetails)"
        )
        serverLog(
            requestId: snapshot.requestId,
            "DEBUG",
            "Warmup: completed \(snapshot.diagnosticDetails)"
        )
    }
}

let backgroundWarmupRunner = BackgroundWarmupRunner()

// InputStyleManager stores custom tables in an unsynchronized process-wide
// dictionary. Background work must use direct input so it never reads that
// registry concurrently with a foreground config reload.
@MainActor func makeBackgroundWarmupComposingText(
    zenzaiRuntimeEnabled: Bool
) -> ComposingText {
    makeWarmupComposingText(
        input: zenzaiRuntimeEnabled ? "にほんご" : "あ",
        inputStyle: .direct
    )
}

@MainActor func makeBackgroundWarmupSnapshot() -> WarmupExecutionSnapshot {
    let contextString = (serverState.config["context"] as? String) ?? ""
    let diagnosticSnapshot = zenzaiDiagnosticSnapshot()
    let warmupComposingText = makeBackgroundWarmupComposingText(
        zenzaiRuntimeEnabled: diagnosticSnapshot.runtimeEnabled
    )
    let input = warmupComposingText.convertTarget
    let useZenzai = effectiveZenzaiEnabledForCandidates(
        isConfigured: diagnosticSnapshot.runtimeEnabled,
        inputCount: warmupComposingText.input.count,
        hiraganaCount: warmupComposingText.convertTarget.count
    )
    configureEngineRuntime()
    let diagnosticDetails = zenzaiDiagnosticDetails(
        snapshot: diagnosticSnapshot,
        contextLength: contextString.count,
        inputCount: warmupComposingText.input.count,
        hiraganaLength: warmupComposingText.convertTarget.count,
        useZenzai: useZenzai
    ) + ";warmup_input_style=direct;background=true"

    return WarmupExecutionSnapshot(
        requestId: serverState.currentRequestId,
        dictionaryURL: serverState.converterDictionaryURL,
        preloadDictionary: backgroundWarmupPreloadsDictionary,
        runtimeDirectoryURL: converterRuntimeDirectoryURL(),
        textReplacer: currentEmojiTextReplacer(),
        zenzaiWeightURL: currentZenzaiModelURL(),
        profile: (serverState.config["profile"] as? String) ?? "",
        context: contextString,
        input: input,
        useZenzai: useZenzai,
        learningCacheBatchCount: serverState.learningCandidateCache.batchCount,
        learningCacheSlotCount: serverState.learningCandidateCache.slotCount,
        learningCacheProtectedSlotCount: serverState.learningCandidateCache.protectedSlotCount,
        diagnosticDetails: diagnosticDetails
    )
}
