import Foundation
import KanaKanjiConverterModule
import Testing
import ffi
@testable import azookey_server

@Suite(.serialized)
struct PendingConsonantPrefixCacheTests {
    private struct ExtractedCandidate {
        let text: String
        let subtext: String
        let hiragana: String?
        let correspondingCount: CInt
        let candidateId: UInt64
    }

    private static func bundledDictionaryURL() -> URL {
        URL(filePath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .appending(path: "azooKey_dictionary_storage/Dictionary")
    }

    @MainActor
    private static func appendOne(_ text: String) {
        var cursor: CInt = 0
        text.withCString { free_c_string(append_text(input: $0, cursorPtr: &cursor)) }
    }

    @MainActor
    private static func appendDirectOne(_ text: String) {
        var cursor: CInt = 0
        text.withCString { free_c_string(append_text_direct(input: $0, cursorPtr: &cursor)) }
    }

    @MainActor
    private static func fetchCandidates() throws -> [ExtractedCandidate] {
        var length: CInt = 0
        let list = get_composed_text(lengthPtr: &length)
        defer { free_candidate_list(list, length) }
        try #require(length >= 0)
        var results: [ExtractedCandidate] = []
        results.reserveCapacity(Int(length))
        for index in 0..<Int(length) {
            let item = try #require(list[index]?.pointee)
            let text = try #require(item.text)
            let subtext = try #require(item.subtext)
            results.append(
                ExtractedCandidate(
                    text: String(cString: text),
                    subtext: String(cString: subtext),
                    hiragana: item.hiragana.map { String(cString: $0) },
                    correspondingCount: item.correspondingCount,
                    candidateId: item.candidateId
                )
            )
        }
        return results
    }

    @MainActor
    private static func populateKyouha() throws {
        clear_text()
        for ch in "kyouha" {
            Self.appendOne(String(ch))
        }
        _ = try Self.fetchCandidates()
        #expect(pendingConsonantPrefixCache != nil)
    }

    @MainActor
    private static func withIsolatedServerState(
        allowNonZenzaiCache: Bool = true,
        experimentalMixedInput: Bool = false,
        learningType: LearningType = .nothing,
        _ body: @MainActor (URL, URL) throws -> Void
    ) throws {
        let tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("azookey-pending-consonant-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }

        let oldConverter = converter
        let oldComposingText = composingText
        let oldSnapshots = composingTextSnapshots
        let oldConfig = config
        let oldExecURL = execURL
        let oldStyle = currentInputStyle
        let oldTable = currentRomajiInputTable
        let oldPrefixes = currentPendingRomajiConsonantPrefixes
        let oldCustomRomajiEnabled = customRomajiTableEnabled
        let oldLearningType = currentLearningType
        let oldLearningDir = currentLearningMemoryDirectoryURL
        let oldLearningCache = learningCandidateCache
        let oldSelectionOverrides = learningSelectionOverrides
        let oldMixedCache = mixedInputConversionCache
        let oldPendingCache = pendingConsonantPrefixCache
        let oldPendingGen = pendingConsonantPrefixCacheGeneration
        let oldDiagnostics = hotPathDiagnostics
        defer {
            converter = oldConverter
            composingText = oldComposingText
            composingTextSnapshots = oldSnapshots
            config = oldConfig
            execURL = oldExecURL
            currentInputStyle = oldStyle
            currentRomajiInputTable = oldTable
            currentPendingRomajiConsonantPrefixes = oldPrefixes
            customRomajiTableEnabled = oldCustomRomajiEnabled
            currentLearningType = oldLearningType
            currentLearningMemoryDirectoryURL = oldLearningDir
            learningCandidateCache = oldLearningCache
            learningSelectionOverrides = oldSelectionOverrides
            mixedInputConversionCache = oldMixedCache
            pendingConsonantPrefixCache = oldPendingCache
            pendingConsonantPrefixCacheGeneration = oldPendingGen
            hotPathDiagnostics = oldDiagnostics
            configureEngineRuntime()
        }

        let dictionaryURL = bundledDictionaryURL()
        converter = KanaKanjiConverter(dictionaryURL: dictionaryURL, preloadDictionary: true)
        composingText = ComposingText()
        composingTextSnapshots.removeAll()
        currentInputStyle = .roman2kana
        currentRomajiInputTable = .defaultRomanToKana
        setCustomRomajiInputStyle(rows: nil)
        currentLearningType = learningType
        currentLearningMemoryDirectoryURL = learningType == .inputAndOutput ? tempDir : nil
        learningCandidateCache.removeAll()
        learningSelectionOverrides.removeAll()
        mixedInputConversionCache = nil
        pendingConsonantPrefixCache = nil
        pendingConsonantPrefixCacheGeneration = 0
        hotPathDiagnostics.resetCounters()
        hotPathDiagnostics.allowNonZenzaiPendingConsonantPrefixCache = allowNonZenzaiCache
        execURL = tempDir
        config = [
            "enable": false,
            "backend": "cpu",
            "profile": "",
            "context": "",
            "rightContext": "",
            "experimentalTypoCorrection": false,
            "experimentalMixedInput": experimentalMixedInput,
            "englishDictionary": true,
            "katakanaEnglishDictionary": true
        ]

        try body(dictionaryURL, tempDir)
    }

    @Test
    func pendingConsonantHitsPreserveEnterSubtextAndLearningContracts() async throws {
        try await MainActor.run {
            try Self.withIsolatedServerState(allowNonZenzaiCache: true, learningType: .inputAndOutput) { _, _ in
                // 1. Build kana prefix "きょうはいい" (8 raw chars) and populate cache.
                for ch in "kyouhaii" {
                    Self.appendOne(String(ch))
                }
                let baseCandidates = try Self.fetchCandidates()
                let baseFirst = try #require(baseCandidates.first)
                #expect(baseFirst.subtext.isEmpty)
                #expect(baseFirst.correspondingCount == 8)
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheStoreCount == 1)
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheHitCount == 0)

                // 2. Single pending consonant "t" -> HIT.
                Self.appendOne("t")
                let afterT = try Self.fetchCandidates()
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheHitCount == 1)
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheStoreCount == 1)
                let tFirst = try #require(afterT.first)
                #expect(tFirst.text == baseFirst.text + "t")
                #expect(tFirst.subtext.isEmpty)
                #expect(tFirst.correspondingCount == 9)
                #expect(tFirst.hiragana == "きょうはいいt")
                #expect(tFirst.candidateId == 0)

                // Partial-span candidates preserve correspondingCount, append "t" to subtext,
                // and receive fresh learning candidate IDs.
                if let basePartialIndex = baseCandidates.firstIndex(where: { !$0.subtext.isEmpty }) {
                    let basePartial = baseCandidates[basePartialIndex]
                    let tPartial = afterT[basePartialIndex]
                    #expect(tPartial.text == basePartial.text)
                    #expect(tPartial.subtext == basePartial.subtext + "t")
                    #expect(tPartial.correspondingCount == basePartial.correspondingCount)
                    #expect(tPartial.candidateId != 0)
                    #expect(consumeLearningCandidate(tPartial.candidateId) != nil)
                }

                // 3. Sokuon "tt" -> "きょうはいいっt" changes kana prefix -> MISS (no false hit).
                Self.appendOne("t")
                let hitsBeforeSokuon = hotPathDiagnostics.pendingConsonantPrefixCacheHitCount
                _ = try Self.fetchCandidates()
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheHitCount == hitsBeforeSokuon)
                #expect(composingText.convertTarget == "きょうはいいっt")

                // 4. Multi-consonant "s" -> "h" -> "i" after fresh kana base.
                clear_text()
                for ch in "kyouhai" {
                    Self.appendOne(String(ch))
                }
                _ = try Self.fetchCandidates()
                let hitsBeforeSH = hotPathDiagnostics.pendingConsonantPrefixCacheHitCount
                Self.appendOne("s")
                let afterS = try Self.fetchCandidates()
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheHitCount == hitsBeforeSH + 1)
                #expect(afterS.first?.text.hasSuffix("s") == true)
                #expect(afterS.first?.subtext.isEmpty == true)

                Self.appendOne("h")
                let afterSH = try Self.fetchCandidates()
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheHitCount == hitsBeforeSH + 2)
                #expect(afterSH.first?.text.hasSuffix("sh") == true)
                #expect(afterSH.first?.subtext.isEmpty == true)
                #expect(afterSH.first?.correspondingCount == CInt(composingText.input.count))

                Self.appendOne("i")
                let hitsBeforeVowel = hotPathDiagnostics.pendingConsonantPrefixCacheHitCount
                _ = try Self.fetchCandidates()
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheHitCount == hitsBeforeVowel)

                // 5. Delayed single "n" -> "んk" ("kyouhaiiten" -> "k") hits with exact count=12.
                clear_text()
                for ch in "kyouhaiiten" {
                    Self.appendOne(String(ch))
                }
                let baseTen = try Self.fetchCandidates()
                let baseTenFirst = try #require(baseTen.first)
                #expect(baseTenFirst.correspondingCount == 11)
                #expect(baseTenFirst.hiragana == "きょうはいいてん")

                let hitsBeforeTenK = hotPathDiagnostics.pendingConsonantPrefixCacheHitCount
                Self.appendOne("k")
                let afterTenK = try Self.fetchCandidates()
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheHitCount == hitsBeforeTenK + 1)
                let tenKFirst = try #require(afterTenK.first)
                #expect(tenKFirst.text == baseTenFirst.text + "k")
                #expect(tenKFirst.subtext.isEmpty)
                #expect(tenKFirst.correspondingCount == 12)
                #expect(tenKFirst.hiragana == "きょうはいいてんk")

                // 6. "n" + "y" ("きょうはn" -> "きょうはny") must MISS because 'n' is not finalized.
                clear_text()
                for ch in "kyouhan" {
                    Self.appendOne(String(ch))
                }
                _ = try Self.fetchCandidates()
                let hitsBeforeNY = hotPathDiagnostics.pendingConsonantPrefixCacheHitCount
                Self.appendOne("y")
                _ = try Self.fetchCandidates()
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheHitCount == hitsBeforeNY)

                // 7. Prolonged sound mark "ー" ("れぽー" -> "t") hits cleanly under a table mapping "-" -> "ー".
                clear_text()
                setCustomRomajiInputStyle(rows: [
                    RomajiTableRow(input: "re", output: "れ", next_input: nil),
                    RomajiTableRow(input: "po", output: "ぽ", next_input: nil),
                    RomajiTableRow(input: "-", output: "ー", next_input: nil),
                    RomajiTableRow(input: "to", output: "と", next_input: nil),
                ])
                for ch in "repo-" {
                    Self.appendOne(String(ch))
                }
                #expect(composingText.convertTarget == "れぽー")
                let baseRepo = try Self.fetchCandidates()
                let baseRepoFirst = try #require(baseRepo.first)
                let hitsBeforeRepoT = hotPathDiagnostics.pendingConsonantPrefixCacheHitCount
                Self.appendOne("t")
                let afterRepoT = try Self.fetchCandidates()
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheHitCount == hitsBeforeRepoT + 1)
                #expect(afterRepoT.first?.text == baseRepoFirst.text + "t")
                #expect(afterRepoT.first?.subtext.isEmpty == true)
                #expect(afterRepoT.first?.correspondingCount == 6)
            }
        }
    }

    @Test
    func mixedInputEnglishDirectUppercaseAndTypoCorrectionNeverFalseHit() async throws {
        try await MainActor.run {
            try Self.withIsolatedServerState(allowNonZenzaiCache: true, experimentalMixedInput: true) { _, _ in
                // 1. Mixed input: "kyouhagit" turns "git" into mixedInputAutomaticStyle on 't' -> MUST MISS.
                for ch in "kyouha" {
                    Self.appendOne(String(ch))
                }
                _ = try Self.fetchCandidates()
                Self.appendOne("g")
                _ = try Self.fetchCandidates()
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheHitCount == 1)

                Self.appendOne("i")
                _ = try Self.fetchCandidates()
                let hitsBeforeGitT = hotPathDiagnostics.pendingConsonantPrefixCacheHitCount
                Self.appendOne("t")
                let afterGit = try Self.fetchCandidates()
                #expect(composingText.convertTarget == "きょうはgit")
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheHitCount == hitsBeforeGitT)
                #expect(afterGit.first?.text.contains("git") == true)

                // Typing 'h' immediately after recognized mixed-input literal "git" MUST MISS.
                let hitsBeforeGitH = hotPathDiagnostics.pendingConsonantPrefixCacheHitCount
                Self.appendOne("h")
                _ = try Self.fetchCandidates()
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheHitCount == hitsBeforeGitH)

                // 2. Pure English word "google": intermediate "ごおg" is indistinguishable from Japanese
                // romaji, but "gl" (non-romaji) and final "e" (normalized to literal "google") MUST MISS.
                clear_text()
                for ch in "goog" {
                    Self.appendOne(String(ch))
                    _ = try Self.fetchCandidates()
                }
                let hitsBeforeGoogleL = hotPathDiagnostics.pendingConsonantPrefixCacheHitCount
                Self.appendOne("l")
                _ = try Self.fetchCandidates()
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheHitCount == hitsBeforeGoogleL)
                Self.appendOne("e")
                let afterGoogle = try Self.fetchCandidates()
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheHitCount == hitsBeforeGoogleL)
                #expect(composingText.convertTarget == "google")
                #expect(afterGoogle.first?.text == "google")

                // Consonant-only pure ASCII start ("gpt", "ssh", "xml") has no kana prefix -> 0 hits.
                clear_text()
                let hitsBeforeConsonantOnly = hotPathDiagnostics.pendingConsonantPrefixCacheHitCount
                for ch in "ssh" {
                    Self.appendOne(String(ch))
                    _ = try Self.fetchCandidates()
                }
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheHitCount == hitsBeforeConsonantOnly)

                // 3. Direct input (Shift temporary latin) invalidates cache and never hits.
                clear_text()
                for ch in "kyouha" {
                    Self.appendOne(String(ch))
                }
                _ = try Self.fetchCandidates()
                let hitsBeforeDirect = hotPathDiagnostics.pendingConsonantPrefixCacheHitCount
                Self.appendDirectOne("t")
                _ = try Self.fetchCandidates()
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheHitCount == hitsBeforeDirect)

                // 4. Uppercase letter after kana never hits.
                clear_text()
                for ch in "kyouha" {
                    Self.appendOne(String(ch))
                }
                _ = try Self.fetchCandidates()
                let hitsBeforeUpper = hotPathDiagnostics.pendingConsonantPrefixCacheHitCount
                Self.appendOne("R")
                _ = try Self.fetchCandidates()
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheHitCount == hitsBeforeUpper)

                // 5. experimentalTypoCorrection = true disables cache completely.
                clear_text()
                config["experimentalTypoCorrection"] = true
                for ch in "kyouhaii" {
                    Self.appendOne(String(ch))
                }
                _ = try Self.fetchCandidates()
                let hitsBeforeTypo = hotPathDiagnostics.pendingConsonantPrefixCacheHitCount
                Self.appendOne("t")
                _ = try Self.fetchCandidates()
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheHitCount == hitsBeforeTypo)

                // 6. Non-romaji English consonant abbreviations (pc, pdf, sql, tv, cd) MUST MISS
                // so user dictionary / abbreviation conversion is never shadowed.
                config["experimentalTypoCorrection"] = false
                config["experimentalMixedInput"] = false
                for abbr in ["pc", "pdf", "sql", "tv", "cd"] {
                    clear_text()
                    for ch in "kyouha" {
                        Self.appendOne(String(ch))
                    }
                    _ = try Self.fetchCandidates()
                    // First consonant may hit (e.g. 'p'), but once the 2nd/3rd consonant forms
                    // a non-romaji sequence like "pc" / "pd" / "pdf" / "sq" / "sql", it MUST MISS.
                    for ch in abbr.dropLast() {
                        Self.appendOne(String(ch))
                        _ = try Self.fetchCandidates()
                    }
                    let hitsBeforeFinal = hotPathDiagnostics.pendingConsonantPrefixCacheHitCount
                    Self.appendOne(String(abbr.last!))
                    _ = try Self.fetchCandidates()
                    #expect(
                        hotPathDiagnostics.pendingConsonantPrefixCacheHitCount == hitsBeforeFinal,
                        "Expected MISS for non-romaji abbreviation '\(abbr)'"
                    )
                }

                // 7. Custom romaji table with consonant-terminated rule (AZIK-like `kt -> こと`)
                // immediately followed by a valid pending consonant (`s`) must hit cleanly without over-scanning.
                clear_text()
                setCustomRomajiInputStyle(rows: [
                    RomajiTableRow(input: "kt", output: "こと", next_input: nil),
                    RomajiTableRow(input: "sa", output: "さ", next_input: nil),
                    RomajiTableRow(input: "sha", output: "しゃ", next_input: nil),
                    RomajiTableRow(input: "ha", output: "は", next_input: nil),
                ])
                for ch in "hakt" {
                    Self.appendOne(String(ch))
                }
                #expect(composingText.convertTarget == "はこと")
                let baseCustom = try Self.fetchCandidates()
                let baseCustomFirst = try #require(baseCustom.first)
                let hitsBeforeCustomS = hotPathDiagnostics.pendingConsonantPrefixCacheHitCount
                Self.appendOne("s")
                let afterCustomS = try Self.fetchCandidates()
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheHitCount == hitsBeforeCustomS + 1)
                #expect(afterCustomS.first?.text == baseCustomFirst.text + "s")
                // Non-prefix consonant 'p' (absent from this custom table) must MISS.
                clear_text()
                for ch in "hakt" {
                    Self.appendOne(String(ch))
                }
                _ = try Self.fetchCandidates()
                let hitsBeforeCustomP = hotPathDiagnostics.pendingConsonantPrefixCacheHitCount
                Self.appendOne("p")
                _ = try Self.fetchCandidates()
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheHitCount == hitsBeforeCustomP)
            }
        }
    }

    @Test
    func invalidatesOnRemoveTextAndShrinkText() async throws {
        try await MainActor.run {
            try Self.withIsolatedServerState(allowNonZenzaiCache: true) { _, _ in
                try Self.populateKyouha()
                var cursor: CInt = 0
                free_c_string(remove_text(cursorPtr: &cursor))
                #expect(pendingConsonantPrefixCache == nil)

                try Self.populateKyouha()
                free_c_string(shrink_text(offset: 2))
                #expect(pendingConsonantPrefixCache == nil)
            }
        }
    }

    @Test
    func invalidatesOnMoveCursorAndSkipsNonEndCursor() async throws {
        try await MainActor.run {
            try Self.withIsolatedServerState(allowNonZenzaiCache: true) { _, _ in
                try Self.populateKyouha()
                var cursor: CInt = 0
                free_c_string(move_cursor(offset: -1, cursorPtr: &cursor))
                #expect(pendingConsonantPrefixCache == nil)

                // Even if a cache entry exists, a non-end cursor position must never hit or store.
                try Self.populateKyouha()
                Self.appendOne("t")
                _ = composingText.moveCursorFromCursorPosition(count: -1)
                let hitsBeforeNonEnd = hotPathDiagnostics.pendingConsonantPrefixCacheHitCount
                _ = try Self.fetchCandidates()
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheHitCount == hitsBeforeNonEnd)
                #expect(pendingConsonantPrefixCache == nil)
            }
        }
    }

    @Test
    func invalidatesOnContextAndSnapshotAndClauseOps() async throws {
        try await MainActor.run {
            try Self.withIsolatedServerState(allowNonZenzaiCache: true) { _, _ in
                try Self.populateKyouha()
                "新しい文脈".withCString { set_context(context: $0) }
                #expect(pendingConsonantPrefixCache == nil)

                try Self.populateKyouha()
                config["rightContextSupported"] = true
                "新しい文脈".withCString { left in
                    "右文脈".withCString { right in
                        set_surrounding_context(context: left, rightContext: right)
                    }
                }
                #expect(pendingConsonantPrefixCache == nil)

                try Self.populateKyouha()
                push_composing_text_snapshot(selectedCandidateId: 0)
                pop_composing_text_snapshot(selectedCandidateId: 0)
                #expect(pendingConsonantPrefixCache == nil)

                try Self.populateKyouha()
                var applied: CInt = 0
                var adjusted: CInt = 0
                var cursorOffset: CInt = 0
                free_c_string(
                    adjust_clause_boundary(
                        currentInputCount: 4,
                        direction: -1,
                        appliedPtr: &applied,
                        adjustedInputCountPtr: &adjusted,
                        cursorOffsetPtr: &cursorOffset
                    )
                )
                #expect(pendingConsonantPrefixCache == nil)

                try Self.populateKyouha()
                var prefixLength: CInt = 0
                let prefixList = get_composed_text_for_cursor_prefix(
                    requiredInputCount: 6,
                    lengthPtr: &prefixLength
                )
                free_candidate_list(prefixList, prefixLength)
                #expect(pendingConsonantPrefixCache == nil)
            }
        }
    }

    @Test
    func cacheStaysInactiveWhenZenzaiIsOffInProduction() async throws {
        try await MainActor.run {
            try Self.withIsolatedServerState(allowNonZenzaiCache: false) { _, _ in
                for ch in "kyouhaii" {
                    Self.appendOne(String(ch))
                }
                _ = try Self.fetchCandidates()
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheStoreCount == 0)
                Self.appendOne("t")
                _ = try Self.fetchCandidates()
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheHitCount == 0)
            }
        }
    }

    @Test
    func realZenzaiModelPendingConsonantCacheHitsWithoutBreakingConversion() async throws {
        guard let modelPath = ProcessInfo.processInfo.environment["AZOOKEY_ZENZAI_TEST_MODEL"],
              !modelPath.isEmpty else {
            return
        }
        let modelURL = URL(filePath: modelPath)
        try await MainActor.run {
            try Self.withIsolatedServerState(allowNonZenzaiCache: false) { _, _ in
                KanaKanjiConverterEngineRuntime.configure(gpuLayerCount: 0)
                execURL = modelURL.deletingLastPathComponent()
                config = [
                    "enable": true,
                    "backend": "cpu",
                    "modelFilename": modelURL.lastPathComponent,
                    "rightContextSupported": modelURL.lastPathComponent == "zenz-v3.2-small.gguf",
                    "profile": "",
                    "context": "",
                    "rightContext": "",
                    "experimentalTypoCorrection": false,
                    "experimentalMixedInput": false,
                    "englishDictionary": true,
                    "katakanaEnglishDictionary": true
                ]

                for ch in "kyouhaiitenkidesu" {
                    Self.appendOne(String(ch))
                    _ = try Self.fetchCandidates()
                }
                // After inputCount >= 4 ("kyou"), pending consonants h, t, k, d, s should hit the cache.
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheHitCount >= 5)
                #expect(hotPathDiagnostics.pendingConsonantPrefixCacheStoreCount >= 5)
                let finalCandidates = try Self.fetchCandidates()
                let first = try #require(finalCandidates.first)
                #expect(!first.text.isEmpty)
                #expect(first.subtext.isEmpty)
                #expect(first.correspondingCount == 17)
                #expect(converter.zenzStatus == "load \(modelURL.absoluteString)")
            }
        }
    }
}
