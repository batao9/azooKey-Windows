import Foundation
import KanaKanjiConverterModule
import Testing
import ffi
@testable import azookey_server

@Suite(.serialized)
struct HybridSupplementConversionTests {
    private static func bundledDictionaryURL() -> URL {
        URL(filePath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .appending(path: "azooKey_dictionary_storage/Dictionary")
    }

    @MainActor
    private static func extractCandidates(
        from list: UnsafeMutablePointer<UnsafeMutablePointer<FFICandidate>?>,
        length: CInt
    ) throws -> [(text: String, correspondingCount: CInt)] {
        try #require(length >= 0)
        var results: [(String, CInt)] = []
        results.reserveCapacity(Int(length))
        for index in 0..<Int(length) {
            let candidate = try #require(list[index]?.pointee)
            let text = try #require(candidate.text)
            results.append((String(cString: text), candidate.correspondingCount))
        }
        return results
    }

    @MainActor
    private static func withIsolatedServerState(
        _ body: (URL, URL) throws -> Void
    ) throws {
        let tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("azookey-hybrid-supplement-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }

        let oldConverter = converter
        let oldSkippedExactCount = skippedRedundantExactClauseCount
        let oldNonZenzaiExactCount = nonZenzaiExactClauseFallbackCount
        let oldExactClauseThreshold = cursorPrefixExactClauseSupplementCandidateThreshold
        let oldComposingText = composingText
        let oldSnapshots = composingTextSnapshots
        let oldConfig = config
        let oldExecURL = execURL
        let oldStyle = currentInputStyle
        let oldLearningType = currentLearningType
        let oldLearningDir = currentLearningMemoryDirectoryURL
        let oldLearningCache = learningCandidateCache
        let oldSelectionOverrides = learningSelectionOverrides
        defer {
            converter = oldConverter
            skippedRedundantExactClauseCount = oldSkippedExactCount
            nonZenzaiExactClauseFallbackCount = oldNonZenzaiExactCount
            cursorPrefixExactClauseSupplementCandidateThreshold = oldExactClauseThreshold
            composingText = oldComposingText
            composingTextSnapshots = oldSnapshots
            config = oldConfig
            execURL = oldExecURL
            currentInputStyle = oldStyle
            currentLearningType = oldLearningType
            currentLearningMemoryDirectoryURL = oldLearningDir
            learningCandidateCache = oldLearningCache
            learningSelectionOverrides = oldSelectionOverrides
            configureEngineRuntime()
        }

        let dictionaryURL = bundledDictionaryURL()
        converter = KanaKanjiConverter(dictionaryURL: dictionaryURL, preloadDictionary: true)
        skippedRedundantExactClauseCount = 0
        nonZenzaiExactClauseFallbackCount = 0
        composingText = ComposingText()
        composingTextSnapshots.removeAll()
        currentInputStyle = .roman2kana
        currentLearningType = .nothing
        currentLearningMemoryDirectoryURL = nil
        learningCandidateCache.removeAll()
        learningSelectionOverrides.removeAll()
        execURL = tempDir
        // Use vulkan backend so effectiveZenzaiRuntimeEnabled stays true regardless of CPU SIMD flags.
        config = [
            "enable": true,
            "backend": "vulkan",
            "profile": "",
            "context": "",
            "rightContext": ""
        ]

        try body(dictionaryURL, tempDir)
    }

    @Test
    func singleConverterHybridPathMatchesExpectedCandidates() async throws {
        try await MainActor.run {
            try Self.withIsolatedServerState { dictionaryURL, _ in
                composingText.insertAtCursorPosition("kyouhaiitenkidesu", inputStyle: .roman2kana)

                var actualLength: CInt = 0
                let actualList = get_composed_text(lengthPtr: &actualLength)
                defer { free_candidate_list(actualList, actualLength) }
                let actualCandidates = try Self.extractCandidates(from: actualList, length: actualLength)

                #expect(!actualCandidates.isEmpty)

                let freshConverter = KanaKanjiConverter(dictionaryURL: dictionaryURL, preloadDictionary: true)
                let previewState = makeCandidatePreviewComposingText(from: composingText)
                let expected = freshConverter.requestCandidates(
                    previewState.composingText,
                    options: getOptions(context: "", zenzaiEnabled: false)
                )
                let expectedTexts = expected.mainResults.map {
                    constructCandidateString(candidate: $0, hiragana: previewState.composingText.convertTarget)
                }
                #expect(actualCandidates.map(\.text) == expectedTexts)
            }
        }
    }

    @Test
    func cursorPrefixExactClauseSkipsRedundantAndUsesNonZenzaiForShortClause() async throws {
        try await MainActor.run {
            try Self.withIsolatedServerState { _, _ in
                cursorPrefixExactClauseSupplementCandidateThreshold = 100

                // Full-prefix single clause skips redundant exactClause conversion.
                composingText.insertAtCursorPosition("pupupupupu", inputStyle: .roman2kana)
                var fullLength: CInt = 0
                let fullList = get_composed_text_for_cursor_prefix(
                    requiredInputCount: Int32(composingText.input.count),
                    lengthPtr: &fullLength
                )
                defer { free_candidate_list(fullList, fullLength) }
                let fullCandidates = try Self.extractCandidates(from: fullList, length: fullLength)

                #expect(!fullCandidates.isEmpty)
                #expect(fullCandidates.count < cursorPrefixExactClauseSupplementCandidateThreshold)
                #expect(skippedRedundantExactClauseCount == 1)
                #expect(nonZenzaiExactClauseFallbackCount == 0)

                // Short first clause ("を", 2 inputs / 1 hiragana) runs exactClause without Zenzai.
                composingText = ComposingText()
                composingText.insertAtCursorPosition("woaruteidonagaibunsyou", inputStyle: .roman2kana)
                var shortLength: CInt = 0
                let shortList = get_composed_text_for_cursor_prefix(
                    requiredInputCount: -1,
                    lengthPtr: &shortLength
                )
                defer { free_candidate_list(shortList, shortLength) }
                let shortCandidates = try Self.extractCandidates(from: shortList, length: shortLength)

                #expect(!shortCandidates.isEmpty)
                let firstClauseCount = try #require(shortCandidates.first?.correspondingCount)
                #expect(Int(firstClauseCount) < minInputCountForZenzaiCandidates)
                #expect(skippedRedundantExactClauseCount == 1)
                #expect(nonZenzaiExactClauseFallbackCount == 1)
            }
        }
    }

    @Test(.enabled(if: ProcessInfo.processInfo.environment["AZOOKEY_ZENZAI_TEST_MODEL"] != nil))
    func realModelHybridSupplementAndExactClauseOptimization() async throws {
        let modelPath = try #require(ProcessInfo.processInfo.environment["AZOOKEY_ZENZAI_TEST_MODEL"])
        let modelURL = URL(fileURLWithPath: modelPath)
        try #require(FileManager.default.fileExists(atPath: modelURL.path))

        try await MainActor.run {
            try Self.withIsolatedServerState { _, _ in
                KanaKanjiConverterEngineRuntime.configure(gpuLayerCount: 0)
                execURL = modelURL.deletingLastPathComponent()
                config = [
                    "enable": true,
                    "backend": "cpu",
                    "modelFilename": modelURL.lastPathComponent,
                    "rightContextSupported": modelURL.lastPathComponent == "zenz-v3.2-small.gguf",
                    "profile": "",
                    "context": "",
                    "rightContext": ""
                ]

                composingText.insertAtCursorPosition("kyouhaiitenkidesu", inputStyle: .roman2kana)
                let previewState = makeCandidatePreviewComposingText(from: composingText)
                let hybrid = converter.requestCandidatesWithNormalNBestSupplement(
                    previewState.composingText,
                    options: getOptions(context: "", zenzaiEnabled: true, requestRichCandidates: true)
                )
                let liveHybrid = converter.requestCandidatesWithNormalNBestSupplement(
                    previewState.composingText,
                    options: getOptions(context: "", zenzaiEnabled: true, requestRichCandidates: false)
                )
                #expect(!hybrid.primary.mainResults.isEmpty)
                #expect(!liveHybrid.primary.mainResults.isEmpty)
                #expect(liveHybrid.primary.mainResults.first?.text == hybrid.primary.mainResults.first?.text)
                let supplement = try #require(hybrid.normalNBestSupplement)
                let liveSupplement = try #require(liveHybrid.normalNBestSupplement)
                #expect(!supplement.mainResults.isEmpty)
                #expect(!liveSupplement.mainResults.isEmpty)
                #expect(liveSupplement.mainResults.map(\.text) == supplement.mainResults.map(\.text))

                var composedLength: CInt = 0
                let composedList = get_composed_text(lengthPtr: &composedLength)
                defer { free_candidate_list(composedList, composedLength) }
                let composedCandidates = try Self.extractCandidates(from: composedList, length: composedLength)
                #expect(!composedCandidates.isEmpty)
                #expect(composedCandidates.first?.text == hybrid.primary.mainResults.first?.text)

                // Incremental live typing -> cursor-prefix clause entry -> edit continuity
                // exercises shared `requestRichCandidates: false` without ZenzaiCache mode flips.
                composingText = ComposingText()
                var cursor: CInt = 0
                for ch in "kyouhaiitenkidesu" {
                    let appended = String(ch).withCString { append_text(input: $0, cursorPtr: &cursor) }
                    free_c_string(appended)
                    var stepLen: CInt = 0
                    let stepList = get_composed_text(lengthPtr: &stepLen)
                    free_candidate_list(stepList, stepLen)
                    #expect(stepLen > 0)
                }
                var clauseLen: CInt = 0
                let clauseList = get_composed_text_for_cursor_prefix(requiredInputCount: -1, lengthPtr: &clauseLen)
                defer { free_candidate_list(clauseList, clauseLen) }
                let clauseCandidates = try Self.extractCandidates(from: clauseList, length: clauseLen)
                #expect(!clauseCandidates.isEmpty)
                let removed = remove_text(cursorPtr: &cursor)
                free_c_string(removed)
                for ch in "su" {
                    let reappended = String(ch).withCString { append_text(input: $0, cursorPtr: &cursor) }
                    free_c_string(reappended)
                }
                var afterEditLen: CInt = 0
                let afterEditList = get_composed_text(lengthPtr: &afterEditLen)
                defer { free_candidate_list(afterEditList, afterEditLen) }
                let afterEditCandidates = try Self.extractCandidates(from: afterEditList, length: afterEditLen)
                #expect(!afterEditCandidates.isEmpty)
                #expect(afterEditCandidates.first?.text == hybrid.primary.mainResults.first?.text)

                // Exact-clause skip & short-clause non-Zenzai routing with real model loaded.
                cursorPrefixExactClauseSupplementCandidateThreshold = 100
                composingText = ComposingText()
                composingText.insertAtCursorPosition("pupupupupu", inputStyle: .roman2kana)
                var fullLength: CInt = 0
                let fullList = get_composed_text_for_cursor_prefix(
                    requiredInputCount: Int32(composingText.input.count),
                    lengthPtr: &fullLength
                )
                defer { free_candidate_list(fullList, fullLength) }
                #expect(fullLength > 0)
                #expect(skippedRedundantExactClauseCount == 1)

                composingText = ComposingText()
                composingText.insertAtCursorPosition("woaruteidonagaibunsyou", inputStyle: .roman2kana)
                var shortLength: CInt = 0
                let shortList = get_composed_text_for_cursor_prefix(
                    requiredInputCount: -1,
                    lengthPtr: &shortLength
                )
                defer { free_candidate_list(shortList, shortLength) }
                #expect(shortLength > 0)
                #expect(nonZenzaiExactClauseFallbackCount == 1)
            }
        }
    }

    @Test
    func liveTypingOptionsDisableRichCandidatesWhileDefaultKeepsRichCandidates() async throws {
        try await MainActor.run {
            try Self.withIsolatedServerState { _, tempDir in
                let expectedWeight = tempDir.appendingPathComponent("zenz.gguf")
                let defaultOptions = getOptions(context: "川の", zenzaiEnabled: true)
                let liveOptions = getOptions(
                    context: "川の",
                    zenzaiEnabled: true,
                    requestRichCandidates: false
                )
                let disabledOptions = getOptions(
                    context: "川の",
                    zenzaiEnabled: false,
                    requestRichCandidates: false
                )

                #expect(defaultOptions.zenzaiMode == .on(
                    weight: expectedWeight,
                    inferenceLimit: 1,
                    requestRichCandidates: true,
                    personalizationMode: nil,
                    versionDependentMode: .v3(.init(profile: "", leftSideContext: "川の"))
                ))
                #expect(liveOptions.zenzaiMode == .on(
                    weight: expectedWeight,
                    inferenceLimit: 1,
                    requestRichCandidates: false,
                    personalizationMode: nil,
                    versionDependentMode: .v3(.init(profile: "", leftSideContext: "川の"))
                ))
                #expect(disabledOptions.zenzaiMode == .off)
            }
        }
    }

    @Test
    func constructCandidateStringAndHybridMergeWithDisplayTextPreserveExactOutput() async throws {
        try await MainActor.run {
            try Self.withIsolatedServerState { _, _ in
                let fullCandidate = Candidate(
                    text: "今日は",
                    value: -1,
                    composingCount: .inputCount(6),
                    lastMid: MIDData.一般.mid,
                    data: [
                        DicdataElement(word: "今日", ruby: "キョウ", cid: CIDData.一般名詞.cid, mid: MIDData.一般.mid, value: -1),
                        DicdataElement(word: "は", ruby: "ハ", cid: CIDData.一般名詞.cid, mid: MIDData.一般.mid, value: -1)
                    ]
                )
                let overflowingCandidate = Candidate(
                    text: "今日晴れ",
                    value: -2,
                    composingCount: .inputCount(6),
                    lastMid: MIDData.一般.mid,
                    data: [
                        DicdataElement(word: "今日", ruby: "キョウ", cid: CIDData.一般名詞.cid, mid: MIDData.一般.mid, value: -1),
                        DicdataElement(word: "晴れ", ruby: "ハレ", cid: CIDData.一般名詞.cid, mid: MIDData.一般.mid, value: -1)
                    ]
                )
                let duplicateNormalCandidate = Candidate(
                    text: "今日は",
                    value: -3,
                    composingCount: .inputCount(6),
                    lastMid: MIDData.一般.mid,
                    data: fullCandidate.data
                )
                let alternativeNormalCandidate = Candidate(
                    text: "きょうは",
                    value: -4,
                    composingCount: .inputCount(6),
                    lastMid: MIDData.一般.mid,
                    data: [
                        DicdataElement(word: "きょうは", ruby: "キョウハ", cid: CIDData.一般名詞.cid, mid: MIDData.一般.mid, value: -4)
                    ]
                )

                let hiragana = "きょうは"
                #expect(constructCandidateString(candidate: fullCandidate, hiragana: hiragana) == "今日は")
                #expect(constructCandidateString(candidate: fullCandidate, hiragana: hiragana, hiraganaCount: hiragana.count) == "今日は")
                #expect(constructCandidateString(candidate: overflowingCandidate, hiragana: hiragana) == "今日は")
                #expect(constructCandidateString(candidate: overflowingCandidate, hiragana: hiragana, hiraganaCount: hiragana.count) == "今日は")
                let overflowingHiragana = "きょうあ"
                #expect(constructCandidateString(candidate: overflowingCandidate, hiragana: overflowingHiragana) == "今日あ")
                #expect(constructCandidateString(candidate: overflowingCandidate, hiragana: overflowingHiragana, hiraganaCount: overflowingHiragana.count) == "今日あ")

                let mergedWithText = mergeZenzaiMainResultsWithNormalNBestWithDisplayText(
                    zenzaiResults: [fullCandidate],
                    normalNBestResults: [duplicateNormalCandidate, overflowingCandidate, alternativeNormalCandidate],
                    hiragana: hiragana,
                    hiraganaCount: hiragana.count
                )
                let mergedCandidates = mergeZenzaiMainResultsWithNormalNBest(
                    zenzaiResults: [fullCandidate],
                    normalNBestResults: [duplicateNormalCandidate, overflowingCandidate, alternativeNormalCandidate],
                    hiragana: hiragana
                )
                #expect(mergedWithText.map(\.displayText) == ["今日は", "きょうは"])
                #expect(mergedWithText.map(\.candidate.text) == mergedCandidates.map(\.text))
                #expect(
                    mergedWithText.map(\.displayText)
                        == mergedCandidates.map { constructCandidateString(candidate: $0, hiragana: hiragana) }
                )
            }
        }
    }
}
