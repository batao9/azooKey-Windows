import Foundation
import KanaKanjiConverterModule
import Testing
import ffi
@testable import azookey_server

@Suite(.serialized)
struct ParallelSupplementConversionTests {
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
            .appendingPathComponent("azookey-exact-clause-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }

        let oldConverter = converter
        let oldSupplement = normalNBestSupplementConverter
        let oldSkippedExactCount = skippedRedundantExactClauseCount
        let oldExactClauseSupplementCount = exactClauseSupplementConverterUseCount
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
            normalNBestSupplementConverter = oldSupplement
            skippedRedundantExactClauseCount = oldSkippedExactCount
            exactClauseSupplementConverterUseCount = oldExactClauseSupplementCount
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
        normalNBestSupplementConverter = KanaKanjiConverter(dictionaryURL: dictionaryURL, preloadDictionary: true)
        skippedRedundantExactClauseCount = 0
        exactClauseSupplementConverterUseCount = 0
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
    func normalNBestSupplementMatchesExpectedMerge() async throws {
        try await MainActor.run {
            try Self.withIsolatedServerState { dictionaryURL, _ in
                composingText.insertAtCursorPosition("kyouhaiitenkidesu", inputStyle: .roman2kana)

                var actualLength: CInt = 0
                let actualList = get_composed_text(lengthPtr: &actualLength)
                defer { free_candidate_list(actualList, actualLength) }
                let actualCandidates = try Self.extractCandidates(from: actualList, length: actualLength)

                #expect(!actualCandidates.isEmpty)

                let serialPrimary = KanaKanjiConverter(dictionaryURL: dictionaryURL, preloadDictionary: true)
                let serialSupplement = KanaKanjiConverter(dictionaryURL: dictionaryURL, preloadDictionary: true)
                let previewState = makeCandidatePreviewComposingText(from: composingText)
                let zenzaiOptions = getOptions(context: "", zenzaiEnabled: true)
                var normalOptions = zenzaiOptions
                normalOptions.zenzaiMode = .off
                let serialZenzai = serialPrimary.requestCandidates(previewState.composingText, options: zenzaiOptions)
                let serialNormal = serialSupplement.requestCandidates(previewState.composingText, options: normalOptions)
                let serialMerged = mergeZenzaiMainResultsWithNormalNBest(
                    zenzaiResults: serialZenzai.mainResults,
                    normalNBestResults: serialNormal.mainResults,
                    hiragana: previewState.composingText.convertTarget
                )
                let expectedTexts = serialMerged.map {
                    constructCandidateString(candidate: $0, hiragana: previewState.composingText.convertTarget)
                }
                #expect(actualCandidates.map(\.text) == expectedTexts)
            }
        }
    }

    @Test
    func cursorPrefixExactClauseSkipsRedundantAndRoutesShortClauseToSupplement() async throws {
        try await MainActor.run {
            try Self.withIsolatedServerState { _, _ in
                // Raise threshold so both single-clause and short-first-clause paths deterministically
                // enter the exactClause supplement branch regardless of dictionary candidate counts.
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

                // Short first clause ("を", 2 inputs / 1 hiragana) routes exactClause to supplement without Zenzai.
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
                #expect(exactClauseSupplementConverterUseCount == 1)
            }
        }
    }
}
