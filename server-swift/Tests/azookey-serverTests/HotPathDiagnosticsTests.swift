import Foundation
@testable import KanaKanjiConverterModule
import Testing
@testable import azookey_server

private final class CrashTraceRecorder: @unchecked Sendable {
    private let lock = NSLock()
    private var entries: [(operation: String, stage: String, state: String)] = []

    func reset() {
        lock.lock()
        entries.removeAll()
        lock.unlock()
    }

    func append(operation: String, stage: String, state: String) {
        lock.lock()
        entries.append((operation, stage, state))
        lock.unlock()
    }

    func snapshot() -> [(operation: String, stage: String, state: String)] {
        lock.lock()
        defer { lock.unlock() }
        return entries
    }
}

private let testCrashTraceRecorder = CrashTraceRecorder()

private func testDisabledCallback() -> Bool { false }
private func testDisabledLevelCallback(_: UnsafePointer<CChar>?) -> Bool { false }
private func testEnabledCrashTraceCallback() -> Bool { true }
private func testRecordCrashTraceCallback(
    operation: UnsafePointer<CChar>?,
    stage: UnsafePointer<CChar>?,
    state: UnsafePointer<CChar>?,
    details _: UnsafePointer<CChar>?
) {
    testCrashTraceRecorder.append(
        operation: operation.map { String(cString: $0) } ?? "",
        stage: stage.map { String(cString: $0) } ?? "",
        state: state.map { String(cString: $0) } ?? ""
    )
}

@Suite(.serialized)
struct HotPathDiagnosticsTests {
    @Test func configureEngineRuntimeSkipsRedundantSdkCallsWhenLayerCountIsUnchanged() async {
        await MainActor.run {
            let savedConfig = config
            defer {
                config = savedConfig
                configureEngineRuntime()
            }

            config["enable"] = true
            config["backend"] = "cuda"
            configureEngineRuntime()
            #expect(engineRuntimeGpuLayerCount == Int32.max)
            let afterCuda = engineRuntimeConfigureCallCount

            for _ in 0..<5 {
                configureEngineRuntime()
            }
            #expect(engineRuntimeConfigureCallCount == afterCuda)

            config["backend"] = "cpu"
            configureEngineRuntime()
            #expect(engineRuntimeGpuLayerCount == 0)
            #expect(engineRuntimeConfigureCallCount == afterCuda + 1)

            configureEngineRuntime()
            #expect(engineRuntimeConfigureCallCount == afterCuda + 1)
        }
    }

    @Test func hotPathCandidateGenerationSkipsDiagnosticDetailsWhenTracingAndLoggingAreDisabled() async throws {
        try await MainActor.run {
            let oldConverter = converter
            let oldSupplement = normalNBestSupplementConverter
            let oldText = composingText
            let oldConfig = config
            let oldStyle = currentInputStyle
            let oldLearning = currentLearningType
            let oldCache = learningCandidateCache
            defer {
                set_server_log_callbacks(nil, nil, nil, nil, nil, nil, nil, nil)
                converter = oldConverter
                normalNBestSupplementConverter = oldSupplement
                composingText = oldText
                config = oldConfig
                currentInputStyle = oldStyle
                currentLearningType = oldLearning
                learningCandidateCache = oldCache
                configureEngineRuntime()
            }

            let package = URL(filePath: #filePath)
                .deletingLastPathComponent()
                .deletingLastPathComponent()
                .deletingLastPathComponent()
            let dictionary = package
                .appending(path: "azooKey_dictionary_storage/Dictionary")
            converter = KanaKanjiConverter(dictionaryURL: dictionary, preloadDictionary: true)
            normalNBestSupplementConverter = KanaKanjiConverter(dictionaryURL: dictionary, preloadDictionary: true)
            currentInputStyle = .roman2kana
            currentLearningType = .nothing
            set_server_log_callbacks(
                testDisabledCallback,
                testDisabledLevelCallback,
                testDisabledCallback,
                nil,
                nil,
                nil,
                testDisabledCallback,
                nil
            )

            for enableZenzai in [false, true] {
                config = ["enable": enableZenzai, "backend": enableZenzai ? "vulkan" : "cpu"]
                composingText = ComposingText()
                composingText.insertAtCursorPosition("kyouhaiitenkidesu", inputStyle: .roman2kana)

                let before = zenzaiDiagnosticDetailsBuildCount
                var length: CInt = 0
                let list = get_composed_text(lengthPtr: &length)
                free_candidate_list(list, length)
                try #require(length > 0)

                var prefixLength: CInt = 0
                let prefixList = get_composed_text_for_cursor_prefix(
                    requiredInputCount: -1,
                    lengthPtr: &prefixLength
                )
                free_candidate_list(prefixList, prefixLength)
                try #require(prefixLength > 0)

                #expect(zenzaiDiagnosticDetailsBuildCount == before)
            }
        }
    }

    @Test func hotPathCandidateGenerationEmitsAtMostBeginAndCompletedCrashTraces() async throws {
        try await MainActor.run {
            let oldConverter = converter
            let oldSupplement = normalNBestSupplementConverter
            let oldText = composingText
            let oldConfig = config
            let oldStyle = currentInputStyle
            let oldLearning = currentLearningType
            let oldCache = learningCandidateCache
            defer {
                set_server_log_callbacks(nil, nil, nil, nil, nil, nil, nil, nil)
                testCrashTraceRecorder.reset()
                converter = oldConverter
                normalNBestSupplementConverter = oldSupplement
                composingText = oldText
                config = oldConfig
                currentInputStyle = oldStyle
                currentLearningType = oldLearning
                learningCandidateCache = oldCache
                configureEngineRuntime()
            }

            let package = URL(filePath: #filePath)
                .deletingLastPathComponent()
                .deletingLastPathComponent()
                .deletingLastPathComponent()
            let dictionary = package
                .appending(path: "azooKey_dictionary_storage/Dictionary")
            converter = KanaKanjiConverter(dictionaryURL: dictionary, preloadDictionary: true)
            normalNBestSupplementConverter = KanaKanjiConverter(dictionaryURL: dictionary, preloadDictionary: true)
            currentInputStyle = .roman2kana
            currentLearningType = .nothing
            set_server_log_callbacks(
                testDisabledCallback,
                testDisabledLevelCallback,
                testDisabledCallback,
                nil,
                nil,
                nil,
                testEnabledCrashTraceCallback,
                testRecordCrashTraceCallback
            )

            config = ["enable": true, "backend": "vulkan"]
            composingText = ComposingText()
            composingText.insertAtCursorPosition("kyouhaiitenkidesu", inputStyle: .roman2kana)

            testCrashTraceRecorder.reset()
            var length: CInt = 0
            let list = get_composed_text(lengthPtr: &length)
            free_candidate_list(list, length)
            try #require(length > 0)
            let composedEntries = testCrashTraceRecorder.snapshot()
            try #require(composedEntries.count == 2)
            #expect(composedEntries[0].operation == "GetComposedText")
            #expect(composedEntries[0].stage == "requestCandidates")
            #expect(composedEntries[0].state == "begin")
            #expect(composedEntries[1].operation == "GetComposedText")
            #expect(composedEntries[1].stage == "requestCandidates")
            #expect(composedEntries[1].state == "completed")

            testCrashTraceRecorder.reset()
            var prefixLength: CInt = 0
            let prefixList = get_composed_text_for_cursor_prefix(
                requiredInputCount: -1,
                lengthPtr: &prefixLength
            )
            free_candidate_list(prefixList, prefixLength)
            try #require(prefixLength > 0)
            let prefixEntries = testCrashTraceRecorder.snapshot()
            try #require(prefixEntries.count == 2)
            #expect(prefixEntries[0].operation == "GetComposedTextForCursorPrefix")
            #expect(prefixEntries[0].stage == "requestCandidates")
            #expect(prefixEntries[0].state == "begin")
            #expect(prefixEntries[1].operation == "GetComposedTextForCursorPrefix")
            #expect(prefixEntries[1].stage == "requestCandidates")
            #expect(prefixEntries[1].state == "completed")

            config = ["enable": false, "backend": "cpu"]
            testCrashTraceRecorder.reset()
            var nonZenzaiLength: CInt = 0
            let nonZenzaiList = get_composed_text(lengthPtr: &nonZenzaiLength)
            free_candidate_list(nonZenzaiList, nonZenzaiLength)
            try #require(nonZenzaiLength > 0)
            #expect(testCrashTraceRecorder.snapshot().isEmpty)
        }
    }
}
