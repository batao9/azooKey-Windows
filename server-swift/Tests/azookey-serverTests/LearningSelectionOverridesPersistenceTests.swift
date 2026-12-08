import Foundation
import KanaKanjiConverterModule
import Testing
import ffi
@testable import azookey_server

@Suite(.serialized)
struct LearningSelectionOverridesPersistenceTests {
    private static func bundledDictionaryURL() -> URL {
        URL(filePath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .appending(path: "azooKey_dictionary_storage/Dictionary")
    }

    @MainActor
    private static func withIsolatedLearningState(
        debounceSeconds: TimeInterval,
        _ body: (URL, URL) throws -> Void
    ) throws {
        let tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("azookey-overrides-async-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }

        learningSelectionOverridesWriter.cancelAndDrain()

        let oldConverter = converter
        let oldSupplement = normalNBestSupplementConverter
        let oldLearningType = currentLearningType
        let oldLearningDir = currentLearningMemoryDirectoryURL
        let oldLearningCache = learningCandidateCache
        let oldSelectionOverrides = learningSelectionOverrides
        let oldDebounce = learningSelectionOverridesSaveDebounceSeconds
        defer {
            learningSelectionOverridesWriter.cancelAndDrain()
            converter = oldConverter
            normalNBestSupplementConverter = oldSupplement
            currentLearningType = oldLearningType
            currentLearningMemoryDirectoryURL = oldLearningDir
            learningCandidateCache = oldLearningCache
            learningSelectionOverrides = oldSelectionOverrides
            learningSelectionOverridesSaveDebounceSeconds = oldDebounce
        }

        let dictionaryURL = bundledDictionaryURL()
        converter = KanaKanjiConverter(dictionaryURL: dictionaryURL, preloadDictionary: true)
        normalNBestSupplementConverter = KanaKanjiConverter(dictionaryURL: dictionaryURL, preloadDictionary: false)
        currentLearningType = .inputAndOutput
        currentLearningMemoryDirectoryURL = tempDir
        learningCandidateCache.removeAll()
        learningSelectionOverrides.removeAll()
        learningSelectionOverridesSaveDebounceSeconds = debounceSeconds
        learningSelectionOverridesWriter.resetCountersForTesting()

        try body(dictionaryURL, tempDir)
    }

    @MainActor
    private static func commitCandidate(
        reading: String,
        output: String,
        memoryURL: URL
    ) throws {
        var source = ComposingText()
        source.insertAtCursorPosition(reading, inputStyle: .direct)
        let options = ConvertRequestOptions(
            N_best: 10,
            requireJapanesePrediction: .disabled,
            requireEnglishPrediction: .disabled,
            keyboardLanguage: .ja_JP,
            learningType: .inputAndOutput,
            memoryDirectoryURL: memoryURL,
            sharedContainerURL: memoryURL,
            textReplacer: .empty,
            specialCandidateProviders: KanaKanjiConverter.defaultSpecialCandidateProviders,
            zenzaiMode: .off,
            metadata: nil
        )
        let candidates = converter.requestCandidates(source, options: options).mainResults
        let index = try #require(candidates.firstIndex { $0.text == output })
        let firstId = try #require(cacheLearningCandidates(candidates))
        let candidateId = learningCandidateId(at: index, batchFirstId: firstId)
        #expect(commit_learning_candidate(candidateId: candidateId, commitKind: 1))
    }

    @Test
    func rapidCommitsCoalesceIntoSingleDebouncedWriteAndSkipNoOpRecommits() async throws {
        try await MainActor.run {
            try Self.withIsolatedLearningState(debounceSeconds: 5.0) { _, memoryURL in
                let overridesURL = memoryURL.appendingPathComponent(
                    learningSelectionOverridesFilename,
                    isDirectory: false
                )

                try Self.commitCandidate(reading: "かとう", output: "果糖", memoryURL: memoryURL)
                #expect(learningSelectionOverrides["カトウ"] == "果糖")
                #expect(learningSelectionOverridesWriter.hasPendingWrite)
                #expect(learningSelectionOverridesWriter.completedWriteCount == 0)
                #expect(!FileManager.default.fileExists(atPath: overridesURL.path))

                // Second commit within debounce window updates memory immediately and replaces pending write.
                try Self.commitCandidate(reading: "かとう", output: "加藤", memoryURL: memoryURL)
                try Self.commitCandidate(reading: "はしる", output: "走る", memoryURL: memoryURL)
                #expect(learningSelectionOverrides["カトウ"] == "加藤")
                #expect(learningSelectionOverrides["ハシル"] == "走る")

                // Explicit flush writes the latest coalesced state once.
                flush_learning_selection_overrides()
                #expect(!learningSelectionOverridesWriter.hasPendingWrite)
                #expect(learningSelectionOverridesWriter.completedWriteCount == 1)

                let data = try Data(contentsOf: overridesURL)
                let persisted = try JSONDecoder().decode([String: String].self, from: data)
                #expect(persisted["カトウ"] == "加藤")
                #expect(persisted["ハシル"] == "走る")

                // Re-committing an already-identical override schedules no additional disk write.
                try Self.commitCandidate(reading: "かとう", output: "加藤", memoryURL: memoryURL)
                #expect(!learningSelectionOverridesWriter.hasPendingWrite)
                flush_learning_selection_overrides()
                #expect(learningSelectionOverridesWriter.completedWriteCount == 1)

                // loadLearningSelectionOverrides flushes pending overrides before reading from disk.
                try Self.commitCandidate(reading: "かとう", output: "果糖", memoryURL: memoryURL)
                #expect(learningSelectionOverridesWriter.hasPendingWrite)
                learningSelectionOverrides.removeAll()
                loadLearningSelectionOverrides()
                #expect(!learningSelectionOverridesWriter.hasPendingWrite)
                #expect(learningSelectionOverrides["カトウ"] == "果糖")
                #expect(learningSelectionOverrides["ハシル"] == "走る")
            }
        }
    }

    @Test
    func resetLearningMemoryCancelsPendingDebouncedWriteWithoutResurrectingFile() async throws {
        let memoryURL = FileManager.default.temporaryDirectory
            .appendingPathComponent("azookey-overrides-reset-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: memoryURL, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: memoryURL) }

        let overridesURL = memoryURL.appendingPathComponent(
            learningSelectionOverridesFilename,
            isDirectory: false
        )

        try await MainActor.run {
            try Self.withIsolatedLearningState(debounceSeconds: 0.08) { _, _ in
                currentLearningMemoryDirectoryURL = memoryURL
                try Self.commitCandidate(reading: "かとう", output: "加藤", memoryURL: memoryURL)
                #expect(learningSelectionOverridesWriter.hasPendingWrite)
                #expect(reset_learning_memory())
                #expect(!learningSelectionOverridesWriter.hasPendingWrite)
                #expect(learningSelectionOverrides.isEmpty)
            }
        }

        // Wait past the original debounce window to confirm no stale background write fires.
        try await Task.sleep(for: .milliseconds(200))
        #expect(!FileManager.default.fileExists(atPath: overridesURL.path))
    }

    @Test
    func debouncedWritePersistsAutomaticallyWithoutExplicitFlush() async throws {
        let memoryURL = FileManager.default.temporaryDirectory
            .appendingPathComponent("azookey-overrides-timer-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: memoryURL, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: memoryURL) }

        let overridesURL = memoryURL.appendingPathComponent(
            learningSelectionOverridesFilename,
            isDirectory: false
        )

        try await MainActor.run {
            try Self.withIsolatedLearningState(debounceSeconds: 0.05) { _, _ in
                currentLearningMemoryDirectoryURL = memoryURL
                try Self.commitCandidate(reading: "かとう", output: "加藤", memoryURL: memoryURL)
                #expect(learningSelectionOverridesWriter.hasPendingWrite)
                // Wait on background timer before exiting withIsolatedLearningState's defer.
                let deadline = Date().addingTimeInterval(2.0)
                while (learningSelectionOverridesWriter.hasPendingWrite
                    || learningSelectionOverridesWriter.completedWriteCount == 0)
                    && Date() < deadline
                {
                    Thread.sleep(forTimeInterval: 0.02)
                }
                #expect(!learningSelectionOverridesWriter.hasPendingWrite)
                #expect(learningSelectionOverridesWriter.completedWriteCount == 1)

                let data = try Data(contentsOf: overridesURL)
                let persisted = try JSONDecoder().decode([String: String].self, from: data)
                #expect(persisted["カトウ"] == "加藤")
            }
        }
    }

    @Test
    func identicalRecommitRetriesPersistenceAfterTransientWriteFailure() async throws {
        try await MainActor.run {
            try Self.withIsolatedLearningState(debounceSeconds: 5.0) { _, memoryURL in
                let overridesURL = memoryURL.appendingPathComponent(
                    learningSelectionOverridesFilename,
                    isDirectory: false
                )
                // Creating a directory at selection-overrides.json forces atomic file write failure.
                try FileManager.default.createDirectory(at: overridesURL, withIntermediateDirectories: true)

                try Self.commitCandidate(reading: "かとう", output: "加藤", memoryURL: memoryURL)
                flush_learning_selection_overrides()
                #expect(learningSelectionOverridesWriter.completedWriteCount == 0)
                #expect(learningSelectionOverridesWriter.needsRetryAfterWriteFailure)

                try FileManager.default.removeItem(at: overridesURL)

                // Re-committing the identical selection must retry persistence after the earlier failure.
                try Self.commitCandidate(reading: "かとう", output: "加藤", memoryURL: memoryURL)
                #expect(learningSelectionOverridesWriter.hasPendingWrite)
                flush_learning_selection_overrides()
                #expect(learningSelectionOverridesWriter.completedWriteCount == 1)
                #expect(!learningSelectionOverridesWriter.needsRetryAfterWriteFailure)

                let data = try Data(contentsOf: overridesURL)
                let persisted = try JSONDecoder().decode([String: String].self, from: data)
                #expect(persisted["カトウ"] == "加藤")
            }
        }
    }
}
