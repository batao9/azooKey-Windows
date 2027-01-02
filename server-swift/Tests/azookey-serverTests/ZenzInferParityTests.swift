import Foundation
import KanaKanjiConverterModule
import Testing
@testable import azookey_server

@Test(.enabled(if: ProcessInfo.processInfo.environment["AZOOKEY_ZENZAI_TEST_MODEL"] != nil))
func zenzInferParityAndIndependentConverters() async throws {
    try await MainActor.run {
        let env = ProcessInfo.processInfo.environment
        let modelPath = try #require(env["AZOOKEY_ZENZAI_TEST_MODEL"])
        let modelURL = URL(fileURLWithPath: modelPath)
        let package = URL(filePath: #filePath).deletingLastPathComponent()
            .deletingLastPathComponent().deletingLastPathComponent()
        let dictionary = package.deletingLastPathComponent()
            .appending(path: "target/azookey-english-dictionary/Dictionary")
        let emoji = package.appending(path: "azooKey_emoji_dictionary_storage/EmojiDictionary/emoji_all_E15.1.txt")

        KanaKanjiConverterEngineRuntime.configure(gpuLayerCount: 0)

        func makeConverter() -> KanaKanjiConverter {
            KanaKanjiConverter(dictionaryURL: dictionary, preloadDictionary: true)
        }

        func makeOptions(context: String = "") -> ConvertRequestOptions {
            ConvertRequestOptions(
                N_best: 10,
                requireJapanesePrediction: .disabled,
                requireEnglishPrediction: .disabled,
                keyboardLanguage: .ja_JP,
                learningType: .nothing,
                memoryDirectoryURL: package,
                sharedContainerURL: package,
                textReplacer: .init { emoji },
                specialCandidateProviders: nil,
                zenzaiMode: .on(
                    weight: modelURL,
                    inferenceLimit: 1,
                    requestRichCandidates: false,
                    personalizationMode: nil,
                    versionDependentMode: .v3(.init(profile: "", leftSideContext: context))
                ),
                metadata: .init(versionString: "ZenzInfer parity test")
            )
        }

        // Foreground + second independent converter (mirrors BackgroundWarmupRunner).
        let foreground = makeConverter()
        let secondary = makeConverter()
        defer {
            foreground.stopComposition()
            secondary.stopComposition()
        }

        // 1. Basic conversion + backend diagnostic check.
        var basic = ComposingText()
        basic.insertAtCursorPosition("きょうはいいてんきです", inputStyle: .direct)
        let basicRes = foreground.requestCandidates(basic, options: makeOptions())
        try #require(foreground.zenzStatus == "load \(modelURL.absoluteString)")
        try #require(!basicRes.mainResults.isEmpty)
        let topBasic = basicRes.mainResults[0].text
        try #require(topBasic.contains("天気"), "Unexpected basic conversion top: \(topBasic)")

        let diag = KanaKanjiConverterEngineRuntime.activeZenzBackendDiagnostics
        if let requested = env["AZOOKEY_ZENZ_ENGINE"]?
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .lowercased(),
           requested == "zenzinfer" || requested == "llama"
        {
            try #require(diag.engine == requested)
        }

        // 2. Context disambiguation (left context + secondary converter isolation).
        var bridge = ComposingText()
        bridge.insertAtCursorPosition("はし", inputStyle: .direct)
        let bridgeRes = foreground.requestCandidates(bridge, options: makeOptions(context: "川に架かる"))
        try #require(bridgeRes.mainResults.first?.text == "橋",
                     "Expected 橋 with context, got \(bridgeRes.mainResults.first?.text ?? "nil")")

        var chop = ComposingText()
        chop.insertAtCursorPosition("はし", inputStyle: .direct)
        let chopRes = secondary.requestCandidates(chop, options: makeOptions(context: "ご飯を食べる"))
        try #require(chopRes.mainResults.first?.text == "箸",
                     "Expected 箸 on secondary converter, got \(chopRes.mainResults.first?.text ?? "nil")")

        // 3. Incremental typing -> Backspace deletion -> retyping with divergent suffix.
        foreground.stopComposition()
        var trace = ComposingText()
        for ch in "kyouhaiitenkidesu" {
            trace.insertAtCursorPosition(String(ch), inputStyle: .roman2kana)
            let preview = makeCandidatePreviewComposingText(from: trace).composingText
            _ = foreground.requestCandidates(preview, options: makeOptions())
        }
        // Delete trailing "desu" (4 chars) and retype "da"
        trace.deleteBackwardFromCursorPosition(count: 2)
        let afterDeletePreview = makeCandidatePreviewComposingText(from: trace).composingText
        let afterDelete = foreground.requestCandidates(afterDeletePreview, options: makeOptions())
        try #require(!afterDelete.mainResults.isEmpty)

        trace.insertAtCursorPosition("da", inputStyle: .roman2kana)
        let retypedPreview = makeCandidatePreviewComposingText(from: trace).composingText
        let retyped = foreground.requestCandidates(retypedPreview, options: makeOptions())
        let retypedTop = retyped.mainResults.first?.text ?? ""
        try #require(retypedTop.contains("天気") && retypedTop.hasSuffix("だ"),
                     "Unexpected retyped conversion after Backspace: \(retypedTop)")

        // 4. Special characters in left context (ASCII space, newline, emoji, fullwidth).
        foreground.stopComposition()
        var special = ComposingText()
        special.insertAtCursorPosition("てんき", inputStyle: .direct)
        let specialRes = foreground.requestCandidates(
            special,
            options: makeOptions(context: "Hello 2026\n☀️ 今日はいい ")
        )
        try #require(specialRes.mainResults.first?.text == "天気",
                     "Unexpected conversion with special context chars: \(specialRes.mainResults.first?.text ?? "nil")")

        // 5. User dictionary entry prompt path (single-word exact reading).
        foreground.stopComposition()
        foreground.importDynamicUserDictionary([
            DicdataElement(word: "azooKeyWindows", ruby: "アズーキー", cid: 1288, mid: 501, value: -5)
        ])
        var userDic = ComposingText()
        userDic.insertAtCursorPosition("あずーきー", inputStyle: .direct)
        let userDicRes = foreground.requestCandidates(userDic, options: makeOptions())
        try #require(userDicRes.mainResults.contains { $0.text == "azooKeyWindows" },
                     "User dictionary word missing from candidates: \(userDicRes.mainResults.prefix(5).map(\.text))")
    }
}
