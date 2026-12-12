import Foundation
import KanaKanjiConverterModule

private func clampedCorrespondingCount(
    composingText: ComposingText,
    rawCount: Int
) -> Int {
    min(composingText.input.count, max(0, rawCount))
}

func inputCharacter(_ element: ComposingText.InputElement) -> Character? {
    switch element.piece {
    case .character(let character):
        character
    case .key(_, let input, _):
        input
    case .compositionSeparator:
        nil
    }
}

func asciiLowercase(_ character: Character) -> Character? {
    let scalars = String(character).unicodeScalars
    guard scalars.count == 1, let scalar = scalars.first else {
        return nil
    }

    let value = scalar.value
    if (65...90).contains(value), let lowered = UnicodeScalar(value + 32) {
        return Character(lowered)
    }
    if (97...122).contains(value) {
        return character
    }
    return nil
}

private func isAsciiRomajiVowel(_ character: Character) -> Bool {
    guard let lowered = asciiLowercase(character) else {
        return false
    }
    switch lowered {
    case "a", "i", "u", "e", "o":
        return true
    default:
        return false
    }
}

private func isAsciiRomajiConsonantExceptN(_ character: Character) -> Bool {
    guard let lowered = asciiLowercase(character) else {
        return false
    }
    return lowered != "n" && !isAsciiRomajiVowel(lowered)
}

private func adjustedCorrespondingCountForDelayedSingleN(
    composingText: ComposingText,
    rawCount: Int
) -> Int {
    let splitAt = clampedCorrespondingCount(composingText: composingText, rawCount: rawCount)
    guard splitAt >= 2, splitAt < composingText.input.count else {
        return splitAt
    }

    let previousElement = composingText.input[splitAt - 2]
    let consumedElement = composingText.input[splitAt - 1]
    let nextElement = composingText.input[splitAt]
    guard previousElement.inputStyle != .direct,
          consumedElement.inputStyle != .direct,
          nextElement.inputStyle != .direct,
          !isMixedInputLiteralStyle(previousElement.inputStyle),
          !isMixedInputLiteralStyle(consumedElement.inputStyle),
          !isMixedInputLiteralStyle(nextElement.inputStyle),
          let previous = inputCharacter(previousElement),
          asciiLowercase(previous) == "n",
          let consumed = inputCharacter(consumedElement),
          isAsciiRomajiConsonantExceptN(consumed),
          let next = inputCharacter(nextElement),
          isAsciiRomajiVowel(next)
    else {
        return splitAt
    }

    return splitAt - 1
}

@MainActor func resolveCandidateComposition(
    composingText: ComposingText,
    candidateComposingCount: ComposingCount
) -> (correspondingCount: Int, remainingConvertTarget: String) {
    var remainingComposingText = composingText
    remainingComposingText.prefixComplete(composingCount: candidateComposingCount)

    let rawCount = composingText.input.count - remainingComposingText.input.count
    let correspondingCount = adjustedCorrespondingCountForDelayedSingleN(
        composingText: composingText,
        rawCount: rawCount
    )
    if correspondingCount != rawCount {
        var adjustedRemainingComposingText = composingText
        adjustedRemainingComposingText.prefixComplete(
            composingCount: .inputCount(correspondingCount)
        )
        return (
            correspondingCount: correspondingCount,
            remainingConvertTarget: adjustedRemainingComposingText.convertTarget
        )
    }

    return (
        correspondingCount: correspondingCount,
        remainingConvertTarget: remainingComposingText.convertTarget
    )
}

@MainActor func makeCandidatePreviewComposingText(
    from composingText: ComposingText
) -> (composingText: ComposingText, syntheticEndOfText: Bool) {
    guard composingText.convertTarget.last == "n" else {
        return (composingText: composingText, syntheticEndOfText: false)
    }

    guard let trailingElement = composingText.input.last else {
        return (composingText: composingText, syntheticEndOfText: false)
    }

    switch trailingElement.piece {
    case .character, .key:
        guard trailingElement.inputStyle != .direct else {
            return (composingText: composingText, syntheticEndOfText: false)
        }
    case .compositionSeparator:
        return (composingText: composingText, syntheticEndOfText: false)
    }

    var previewComposingText = composingText
    let originalConvertTarget = previewComposingText.convertTarget
    previewComposingText.insertAtCursorPosition([
        .init(piece: .compositionSeparator, inputStyle: trailingElement.inputStyle)
    ])

    guard previewComposingText.convertTarget != originalConvertTarget else {
        return (composingText: composingText, syntheticEndOfText: false)
    }

    return (composingText: previewComposingText, syntheticEndOfText: true)
}

@MainActor func makeCandidatePreviewComposingTextForCursorPrefix(
    prefixComposingText: ComposingText,
    suffixAfterCursor: String
) -> (composingText: ComposingText, syntheticEndOfText: Bool) {
    guard suffixAfterCursor.isEmpty else {
        return (composingText: prefixComposingText, syntheticEndOfText: false)
    }

    return makeCandidatePreviewComposingText(from: prefixComposingText)
}

@MainActor func resolveCandidateCompositionForDisplay(
    originalComposingText: ComposingText,
    previewComposingText: ComposingText,
    candidateComposingCount: ComposingCount
) -> CandidateDisplayResolution {
    let originalResolution = resolveCandidateComposition(
        composingText: originalComposingText,
        candidateComposingCount: candidateComposingCount
    )
    let previewResolution = resolveCandidateComposition(
        composingText: previewComposingText,
        candidateComposingCount: candidateComposingCount
    )

    return (
        correspondingCount: originalResolution.correspondingCount,
        remainingConvertTarget: previewResolution.remainingConvertTarget,
        remainingConvertTargetCount: previewResolution.remainingConvertTarget.count
    )
}

typealias CandidateDisplayResolution = (
    correspondingCount: Int,
    remainingConvertTarget: String,
    remainingConvertTargetCount: Int
)

struct CursorPrefixCandidateResult {
    let candidate: Candidate
    let displayText: String
}

private struct CursorPrefixBoundaryCandidate {
    let index: Int
    let correspondingCount: Int
    let score: Int
}

private struct CursorPrefixBoundaryScoringContext {
    let previewHiragana: String
    let previewHiraganaBoundaries: [String.Index]

    init(previewHiragana: String) {
        self.previewHiragana = previewHiragana

        var boundaries = [String.Index]()
        boundaries.append(previewHiragana.startIndex)

        var index = previewHiragana.startIndex
        while index < previewHiragana.endIndex {
            index = previewHiragana.index(after: index)
            boundaries.append(index)
        }
        self.previewHiraganaBoundaries = boundaries
    }

    var previewHiraganaCount: Int {
        max(0, previewHiraganaBoundaries.count - 1)
    }

    func boundaryIndex(afterCharacters count: Int) -> String.Index? {
        guard count >= 0, count < previewHiraganaBoundaries.count else {
            return nil
        }
        return previewHiraganaBoundaries[count]
    }
}

private let cursorPrefixClauseTerminalSuffixes = [
    "ではない",
    "じゃない",
    "である",
    "でした",
    "だった",
    "ました",
    "ません",
    "です",
    "ます",
    "ない",
]

private func cursorPrefixHasCandidateRubyBoundary(
    candidate: Candidate,
    prefixSurfaceCount: Int
) -> Bool {
    var cursor = 0
    for element in candidate.data {
        cursor += element.ruby.count
        if cursor == prefixSurfaceCount {
            return true
        }
        if cursor > prefixSurfaceCount {
            return false
        }
    }
    return false
}

private func cursorPrefixTerminalPhraseBonus(
    context: CursorPrefixBoundaryScoringContext,
    prefixSurfaceCount: Int
) -> Int {
    guard let prefixEndIndex = context.boundaryIndex(afterCharacters: prefixSurfaceCount) else {
        return 0
    }

    for suffix in cursorPrefixClauseTerminalSuffixes {
        let suffixCount = suffix.count
        guard prefixSurfaceCount >= suffixCount else {
            continue
        }

        let suffixStartIndex = context.previewHiragana.index(
            prefixEndIndex,
            offsetBy: -suffixCount
        )
        if context.previewHiragana[suffixStartIndex..<prefixEndIndex].elementsEqual(suffix) {
            return 120
        }
    }
    return 0
}

private func cursorPrefixTokenBoundaryPenalty(
    candidate: Candidate,
    prefixSurfaceCount: Int
) -> Int {
    guard prefixSurfaceCount > 0,
          prefixSurfaceCount < candidate.rubyCount
    else {
        return 0
    }

    return cursorPrefixHasCandidateRubyBoundary(
        candidate: candidate,
        prefixSurfaceCount: prefixSurfaceCount
    ) ? 0 : 160
}

private func cursorPrefixBoundaryScore(
    candidate: Candidate,
    candidateIndex: Int,
    resolution: CandidateDisplayResolution,
    context: CursorPrefixBoundaryScoringContext
) -> Int {
    let remainingCount = resolution.remainingConvertTargetCount
    let prefixSurfaceCount = max(0, context.previewHiraganaCount - remainingCount)
    let terminalBonus = cursorPrefixTerminalPhraseBonus(
        context: context,
        prefixSurfaceCount: prefixSurfaceCount
    )
    let tokenBoundaryPenalty = cursorPrefixTokenBoundaryPenalty(
        candidate: candidate,
        prefixSurfaceCount: prefixSurfaceCount
    )
    // A first-clause result can occasionally consume the first character of
    // the following clause while its displayed ruby stops before it. Such a
    // boundary makes the first Shift+Left change invisible (for example,
    // "ある程度な" -> "ある程度"). Prefer a display-aligned boundary.
    let overconsumedSurfacePenalty = prefixSurfaceCount > candidate.rubyCount ? 160 : 0

    return resolution.correspondingCount * 4
        + terminalBonus
        - tokenBoundaryPenalty
        - overconsumedSurfacePenalty
        - candidateIndex
}

private func preferCursorPrefixBoundary(
    _ candidate: CursorPrefixBoundaryCandidate,
    over current: CursorPrefixBoundaryCandidate?
) -> Bool {
    guard let current else {
        return true
    }
    if candidate.score != current.score {
        return candidate.score > current.score
    }
    if candidate.correspondingCount != current.correspondingCount {
        return candidate.correspondingCount > current.correspondingCount
    }
    return candidate.index < current.index
}

@MainActor func resolveCandidateCompositionForDisplay(
    originalComposingText: ComposingText,
    previewComposingText: ComposingText,
    candidateComposingCount: ComposingCount,
    resolutionCache: inout [String: CandidateDisplayResolution]
) -> CandidateDisplayResolution {
    let cacheKey = String(describing: candidateComposingCount)
    if let cached = resolutionCache[cacheKey] {
        return cached
    }

    let resolved = resolveCandidateCompositionForDisplay(
        originalComposingText: originalComposingText,
        previewComposingText: previewComposingText,
        candidateComposingCount: candidateComposingCount
    )
    resolutionCache[cacheKey] = resolved
    return resolved
}

@MainActor func cursorPrefixCandidateResults(
    mainResults: [Candidate],
    firstClauseResults: [Candidate],
    exactClauseResults: [Candidate] = [],
    originalComposingText: ComposingText,
    previewComposingText: ComposingText,
    previewHiragana: String
) -> [Candidate] {
    cursorPrefixCandidateDisplayResults(
        mainResults: mainResults,
        firstClauseResults: firstClauseResults,
        exactClauseResults: exactClauseResults,
        originalComposingText: originalComposingText,
        previewComposingText: previewComposingText,
        previewHiragana: previewHiragana
    ).map(\.candidate)
}

@MainActor func cursorPrefixCandidateDisplayResults(
    mainResults: [Candidate],
    firstClauseResults: [Candidate],
    exactClauseResults: [Candidate] = [],
    originalComposingText: ComposingText,
    previewComposingText: ComposingText,
    previewHiragana: String
) -> [CursorPrefixCandidateResult] {
    var resolutionCache: [String: CandidateDisplayResolution] = [:]
    let firstClauseCorrespondingCount = cursorPrefixFirstClauseCorrespondingCount(
        firstClauseResults: firstClauseResults,
        originalComposingText: originalComposingText,
        previewComposingText: previewComposingText,
        resolutionCache: &resolutionCache
    )
    return cursorPrefixCandidateDisplayResults(
        mainResults: mainResults,
        firstClauseResults: firstClauseResults,
        exactClauseResults: exactClauseResults,
        firstClauseCorrespondingCount: firstClauseCorrespondingCount,
        originalComposingText: originalComposingText,
        previewComposingText: previewComposingText,
        previewHiragana: previewHiragana,
        resolutionCache: &resolutionCache
    )
}

@MainActor func cursorPrefixCandidateDisplayResults(
    mainResults: [Candidate],
    firstClauseResults: [Candidate],
    exactClauseResults: [Candidate] = [],
    firstClauseCorrespondingCount: Int?,
    originalComposingText: ComposingText,
    previewComposingText: ComposingText,
    previewHiragana: String,
    resolutionCache: inout [String: CandidateDisplayResolution]
) -> [CursorPrefixCandidateResult] {
    let previewHiraganaCount = previewHiragana.count
    guard let firstClauseCorrespondingCount else {
        return mainResults.map {
            CursorPrefixCandidateResult(
                candidate: $0,
                displayText: constructCandidateString(
                    candidate: $0,
                    hiragana: previewHiragana,
                    hiraganaCount: previewHiraganaCount
                )
            )
        }
    }

    var seenTexts = Set<String>()
    var results: [CursorPrefixCandidateResult] = []

    func appendIfNeeded(_ candidate: Candidate) {
        let text = constructCandidateString(
            candidate: candidate,
            hiragana: previewHiragana,
            hiraganaCount: previewHiraganaCount
        )
        guard seenTexts.insert(text).inserted else {
            return
        }
        results.append(CursorPrefixCandidateResult(candidate: candidate, displayText: text))
    }

    func matchesFirstClauseBoundary(_ candidate: Candidate) -> Bool {
        let correspondingCount = resolveCandidateCompositionForDisplay(
            originalComposingText: originalComposingText,
            previewComposingText: previewComposingText,
            candidateComposingCount: candidate.composingCount,
            resolutionCache: &resolutionCache
        ).correspondingCount
        return correspondingCount == firstClauseCorrespondingCount
    }

    for candidate in firstClauseResults {
        guard matchesFirstClauseBoundary(candidate) else {
            continue
        }
        appendIfNeeded(candidate)
    }

    for candidate in mainResults {
        guard matchesFirstClauseBoundary(candidate) else {
            continue
        }
        appendIfNeeded(candidate)
    }

    for candidate in exactClauseResults {
        guard matchesFirstClauseBoundary(candidate) else {
            continue
        }
        appendIfNeeded(candidate)
    }

    return results
}

@MainActor func cursorPrefixFirstClauseCorrespondingCount(
    firstClauseResults: [Candidate],
    originalComposingText: ComposingText,
    previewComposingText: ComposingText
) -> Int? {
    var resolutionCache: [String: CandidateDisplayResolution] = [:]
    return cursorPrefixFirstClauseCorrespondingCount(
        firstClauseResults: firstClauseResults,
        originalComposingText: originalComposingText,
        previewComposingText: previewComposingText,
        resolutionCache: &resolutionCache
    )
}

@MainActor func cursorPrefixFirstClauseCorrespondingCount(
    firstClauseResults: [Candidate],
    originalComposingText: ComposingText,
    previewComposingText: ComposingText,
    resolutionCache: inout [String: CandidateDisplayResolution]
) -> Int? {
    let inputCount = originalComposingText.input.count
    let scoringContext = CursorPrefixBoundaryScoringContext(
        previewHiragana: previewComposingText.convertTarget
    )
    var splitBoundary: CursorPrefixBoundaryCandidate?
    var fallbackBoundary: CursorPrefixBoundaryCandidate?

    for (index, candidate) in firstClauseResults.enumerated() {
        let resolution = resolveCandidateCompositionForDisplay(
            originalComposingText: originalComposingText,
            previewComposingText: previewComposingText,
            candidateComposingCount: candidate.composingCount,
            resolutionCache: &resolutionCache
        )
        guard resolution.correspondingCount > 0 else {
            continue
        }

        let boundary = CursorPrefixBoundaryCandidate(
            index: index,
            correspondingCount: resolution.correspondingCount,
            score: cursorPrefixBoundaryScore(
                candidate: candidate,
                candidateIndex: index,
                resolution: resolution,
                context: scoringContext
            )
        )

        if resolution.correspondingCount < inputCount,
           preferCursorPrefixBoundary(boundary, over: splitBoundary)
        {
            splitBoundary = boundary
        }
        if preferCursorPrefixBoundary(boundary, over: fallbackBoundary) {
            fallbackBoundary = boundary
        }
    }

    return splitBoundary?.correspondingCount ?? fallbackBoundary?.correspondingCount
}

@MainActor func makeCursorPrefixExactClauseComposingText(
    prefixComposingText: ComposingText,
    correspondingCount: Int
) -> ComposingText {
    var clauseComposingText = ComposingText()
    let count = clampedCorrespondingCount(
        composingText: prefixComposingText,
        rawCount: correspondingCount
    )
    clauseComposingText.insertAtCursorPosition(
        Array(prefixComposingText.input.prefix(count))
    )
    return clauseComposingText
}

class SimpleComposingText {
    init(text: String, cursor: Int) {
        self.text = UnsafeMutablePointer<CChar>(mutating: text.utf8String)!
        self.cursor = cursor
    }

    var text: UnsafeMutablePointer<CChar>
    var cursor: Int
}

struct SComposingText {
    var text: UnsafeMutablePointer<CChar>
    var cursor: Int
}

func constructCandidateString(
    candidate: Candidate,
    hiragana: String,
    hiraganaCount: Int? = nil
) -> String {
    var remainingCount = hiraganaCount ?? hiragana.count
    var consumedCount = 0
    var result = ""
    result.reserveCapacity(remainingCount)

    for data in candidate.data {
        let rubyCount = data.ruby.count
        if remainingCount < rubyCount {
            let remainingStart = hiragana.index(hiragana.startIndex, offsetBy: consumedCount)
            result += hiragana[remainingStart...]
            break
        }

        consumedCount += rubyCount
        remainingCount -= rubyCount
        result += data.word
    }

    return result
}

func hiraganaToKatakana(_ text: String) -> String {
    var scalars = String.UnicodeScalarView()
    scalars.reserveCapacity(text.unicodeScalars.count)

    for scalar in text.unicodeScalars {
        let value = scalar.value
        if (0x3041...0x3096).contains(value) || (0x309D...0x309E).contains(value), let converted = UnicodeScalar(value + 0x60) {
            scalars.append(converted)
        } else {
            scalars.append(scalar)
        }
    }

    return String(scalars)
}

func shouldKeepZenzaiAlternativeCandidate(candidate: Candidate, hiragana: String) -> Bool {
    guard candidate.rubyCount >= hiragana.count else {
        return false
    }

    let text = constructCandidateString(candidate: candidate, hiragana: hiragana)
        .trimmingCharacters(in: .whitespacesAndNewlines)
    guard !text.isEmpty else {
        return false
    }

    return text != hiragana && text != hiraganaToKatakana(hiragana)
}

func displayRubyForKeyboardTypoLookup(_ ruby: String) -> String {
    var displayRuby = ruby.replacingOccurrences(of: "-", with: "ー")
    if displayRuby.last == "n" {
        displayRuby.removeLast()
        displayRuby.append("ン")
    }
    return displayRuby
}

private func hasLexicalAlternativeAcrossWholeSpan(
    candidate: Candidate,
    rawTypoSpan: String,
    originalSurfaceRange: Range<Int>? = nil
) -> Bool {
    guard !rawTypoSpan.isEmpty else {
        return false
    }

    let elements = candidate.data.map { element in
        (
            ruby: displayRubyForKeyboardTypoLookup(element.ruby),
            word: element.word,
            isKeyboardTypoCorrection: element.metadata.contains(.isKeyboardTypoCorrection)
        )
    }
    var elementStartOffsets: [Int] = []
    elementStartOffsets.reserveCapacity(elements.count)
    var offset = 0
    for element in elements {
        elementStartOffsets.append(offset)
        offset += element.ruby.count
    }

    for startIndex in elements.indices {
        let startOffset = elementStartOffsets[startIndex]
        if let originalSurfaceRange, startOffset != originalSurfaceRange.lowerBound {
            continue
        }

        var ruby = ""
        var word = ""
        for endIndex in startIndex ..< elements.endIndex {
            let element = elements[endIndex]
            if element.isKeyboardTypoCorrection {
                break
            }
            ruby += element.ruby
            word += element.word

            guard rawTypoSpan.hasPrefix(ruby) else {
                break
            }
            guard ruby == rawTypoSpan else {
                continue
            }

            let endOffset = elementStartOffsets[endIndex]
                + element.ruby.count
            if let originalSurfaceRange, endOffset != originalSurfaceRange.upperBound {
                break
            }
            return hiraganaToKatakana(word) != rawTypoSpan
        }
    }
    return false
}

func confidentKeyboardTypoCorrectionForZenzaiMerge(
    zenzaiResults: [Candidate],
    normalNBestResults: [Candidate],
    hiragana: String
) -> Candidate? {
    guard let zenzaiTop = zenzaiResults.first else {
        return nil
    }

    // Zenzai already selected a path through the bounded rewrite. Preserve its
    // semantic/surface decision (for example, こんにちは vs 今日は).
    guard zenzaiTop.keyboardTypoCorrections.isEmpty else {
        return nil
    }

    let hiraganaCharacters = Array(hiragana)
    var automaticCorrection: KeyboardTypoAutomaticConversion?
    func allowsAutomaticSelection(_ candidate: Candidate) -> Bool {
        if automaticCorrection == nil {
            automaticCorrection = KeyboardTypoAutomaticConversion(hiragana: hiragana)
        }
        return automaticCorrection!.allowsAutomaticSelection(candidate)
    }
    func canPromoteRewriteCandidate(_ candidate: Candidate) -> Bool {
        guard candidate.keyboardTypoCorrections.count == 1,
              allowsAutomaticSelection(candidate),
              let correction = candidate.keyboardTypoCorrections.first,
              correction.originalSurfaceRange.lowerBound >= 0,
              correction.originalSurfaceRange.upperBound <= hiraganaCharacters.count
        else {
            return false
        }

        let rawTypoSpan = hiraganaToKatakana(
            String(hiraganaCharacters[correction.originalSurfaceRange])
        )
        let hasWholeSpanLexicalAlternative = hasLexicalAlternativeAcrossWholeSpan(
            candidate: zenzaiTop,
            rawTypoSpan: rawTypoSpan,
            originalSurfaceRange: correction.originalSurfaceRange
        )
        return !rawTypoSpan.isEmpty && !hasWholeSpanLexicalAlternative
    }

    if let correctedZenzaiCandidate = zenzaiResults.dropFirst().first(where: canPromoteRewriteCandidate) {
        return correctedZenzaiCandidate
    }
    if let normalTop = normalNBestResults.first,
       canPromoteRewriteCandidate(normalTop)
    {
        return normalTop
    }

    guard let normalTop = normalNBestResults.first,
          let correction = keyboardTypoDictionaryCorrectionForAutomaticSelection(in: normalTop),
          allowsAutomaticSelection(normalTop)
    else {
        return nil
    }

    let rawTypoSpan = displayRubyForKeyboardTypoLookup(correction.entry.ruby)
    // Segmentation is not lexical evidence: ご格 + に must not veto
    // ごかくに -> ご確認. A real word covering this exact original span
    // (including a longer user-dictionary word) still protects model output.
    let hasWholeSpanLexicalAlternative = hasSingleLexicalAlternativeCoveringTypoSpan(
        candidate: zenzaiTop,
        originalSurfaceRange: correction.originalSurfaceRange
    )
    guard !rawTypoSpan.isEmpty, !hasWholeSpanLexicalAlternative else {
        return nil
    }
    return normalTop
}

func mergeZenzaiMainResultsWithNormalNBest(
    zenzaiResults: [Candidate],
    normalNBestResults: [Candidate],
    hiragana: String,
    filterZenzaiAlternatives: Bool = true
) -> [Candidate] {
    mergeZenzaiMainResultsWithNormalNBestWithDisplayText(
        zenzaiResults: zenzaiResults,
        normalNBestResults: normalNBestResults,
        hiragana: hiragana,
        filterZenzaiAlternatives: filterZenzaiAlternatives
    ).map(\.candidate)
}

func mergeZenzaiMainResultsWithNormalNBestWithDisplayText(
    zenzaiResults: [Candidate],
    normalNBestResults: [Candidate],
    hiragana: String,
    hiraganaCount: Int? = nil,
    filterZenzaiAlternatives: Bool = true
) -> [(candidate: Candidate, displayText: String)] {
    let resolvedHiraganaCount = hiraganaCount ?? hiragana.count
    var seenTexts = Set<String>()
    seenTexts.reserveCapacity(zenzaiResults.count + normalNBestResults.count)
    var results: [(candidate: Candidate, displayText: String)] = []
    results.reserveCapacity(zenzaiResults.count + normalNBestResults.count)

    func appendIfNeeded(_ candidate: Candidate) {
        let text = constructCandidateString(
            candidate: candidate,
            hiragana: hiragana,
            hiraganaCount: resolvedHiraganaCount
        )
        guard seenTexts.insert(text).inserted else {
            return
        }
        results.append((candidate, text))
    }

    if let correction = confidentKeyboardTypoCorrectionForZenzaiMerge(
        zenzaiResults: zenzaiResults,
        normalNBestResults: normalNBestResults,
        hiragana: hiragana
    ) {
        appendIfNeeded(correction)
    }
    if let topCandidate = zenzaiResults.first {
        appendIfNeeded(topCandidate)
    }
    for candidate in zenzaiResults.dropFirst() {
        if filterZenzaiAlternatives && !shouldKeepZenzaiAlternativeCandidate(candidate: candidate, hiragana: hiragana) {
            continue
        }
        appendIfNeeded(candidate)
    }
    for candidate in normalNBestResults {
        appendIfNeeded(candidate)
    }

    return results
}

func cursorPrefixBoundaryFirstClauseResults(
    zenzaiFirstClauseResults: [Candidate],
    mergedFirstClauseResults: [Candidate]
) -> [Candidate] {
    zenzaiFirstClauseResults.isEmpty ? mergedFirstClauseResults : zenzaiFirstClauseResults
}

@MainActor func requestCandidatesWithOptionalNormalNBestSupplement(
    inputData: ComposingText,
    options: ConvertRequestOptions,
    useZenzai: Bool
) -> HybridConversionResult {
    var result = useZenzai
        ? serverState.converter.requestCandidatesWithNormalNBestSupplement(inputData, options: options)
        : HybridConversionResult(primary: serverState.converter.requestCandidates(inputData, options: options))
    // Static prefix pruning can miss long readings. Preserve regular candidates and their learning metadata.
    guard !serverState.reconversionDictionary.userWordsByReading.isEmpty,
          let entries = serverState.reconversionDictionary.userWordsByReading[hiraganaToKatakana(inputData.convertTarget)] else {
        return result
    }
    supplementExactUserWords(&result.primary.mainResults, entries: entries, count: inputData.convertTarget.count)
    return result
}

func supplementExactUserWords(_ candidates: inout [Candidate], entries: [DicdataElement], count: Int) {
    var seen = Set(candidates.lazy.filter { $0.rubyCount == count }.map(\.text))
    var missing: [Candidate] = []
    for entry in entries where seen.insert(entry.word).inserted {
        missing.append(Candidate(
            text: entry.word, value: entry.value(), composingCount: .surfaceCount(count),
            lastMid: entry.mid, data: [entry]
        ))
    }
    guard !missing.isEmpty else { return }
    // Keep converter ranking when it already selected a registered homophone.
    if missing.count < entries.count {
        candidates.append(contentsOf: missing)
    } else {
        candidates.insert(contentsOf: missing, at: 0)
    }
}

private let maxPendingRomajiConsonantSuffixLength = 3

/// Proper consonant-only prefixes of multi-character rules in `InputTable.defaultRomanToKana`.
/// Restricting the cache to real romaji prefixes prevents false hits on English abbreviations
/// such as `pc`, `tv`, `cd`, `pdf`, `csv`, `sql`, etc.
let defaultPendingRomajiConsonantPrefixes: Set<String> = [
    "b", "c", "d", "f", "g", "h", "j", "k", "l", "m",
    "p", "q", "r", "s", "t", "v", "w", "x", "y", "z",
    "by", "ch", "cy", "dh", "dw", "dy", "fw", "fy", "gw", "gy",
    "hw", "hy", "jy", "kw", "ky", "lk", "lt", "lw", "ly", "my",
    "py", "qw", "ry", "sh", "sw", "sy", "th", "ts", "tw", "ty",
    "wh", "wy", "xk", "xt", "xw", "xy", "zy",
    "lts", "xts"
]

func buildPendingRomajiConsonantPrefixes(from rows: [RomajiTableRow]) -> Set<String> {
    var prefixes: Set<String> = []
    for row in rows {
        let input = normalizeRomajiCell(row.input)
        let output = normalizeRomajiCell(row.output)
        guard input.count >= 2, !output.isEmpty else {
            continue
        }
        let maxPrefixLen = min(input.count - 1, maxPendingRomajiConsonantSuffixLength)
        for length in 1...maxPrefixLen {
            let candidate = String(input.prefix(length))
            if candidate.allSatisfy(isPendingRomajiConsonantAsciiLowercase) {
                prefixes.insert(candidate)
            }
        }
    }
    return prefixes
}


struct PendingConsonantPrefixCacheKey: Equatable {
    let prefixConvertTarget: String
    let prefixInputCount: Int
    let context: String
    let rightContext: String
    let profile: String
    let learningType: LearningType
    let bundledDictionaryMode: BundledDictionaryMode
    let experimentalMixedInput: Bool
    let inputStyleDescription: String
    let generation: UInt64
}

struct CachedPrefixCandidate {
    let text: String
    let remainingConvertTarget: String
    let correspondingCount: Int
    let candidate: Candidate
}

struct PendingConsonantPrefixCacheEntry {
    let key: PendingConsonantPrefixCacheKey
    let candidates: [CachedPrefixCandidate]
}


@MainActor func invalidatePendingConsonantPrefixCache(bumpGeneration: Bool = false) {
    serverState.pendingConsonantPrefixCache = nil
    if bumpGeneration {
        serverState.pendingConsonantPrefixCacheGeneration &+= 1
    }
}

private func isPendingRomajiConsonantAsciiLowercase(_ character: Character) -> Bool {
    guard let ascii = character.asciiValue, ascii >= 0x61 && ascii <= 0x7A else {
        return false
    }
    switch ascii {
    case 0x61, 0x65, 0x69, 0x6F, 0x75, 0x6E: // a, e, i, o, u, n
        return false
    default:
        return true
    }
}

private func isJapaneseKanaOrProlongedMark(_ character: Character) -> Bool {
    guard character.unicodeScalars.count == 1, let scalar = character.unicodeScalars.first else {
        return false
    }
    let value = scalar.value
    return (0x3041...0x3096).contains(value)
        || (0x309D...0x309F).contains(value)
        || (0x30A1...0x30FA).contains(value)
        || value == 0x30FC
}

@MainActor func makePendingConsonantPrefixCacheKey(
    prefixConvertTarget: String,
    prefixInputCount: Int,
    contextString: String
) -> PendingConsonantPrefixCacheKey {
    let rightContext = (serverState.config["rightContextSupported"] as? Bool) == true
        ? ((serverState.config["rightContext"] as? String) ?? "")
        : ""
    return PendingConsonantPrefixCacheKey(
        prefixConvertTarget: prefixConvertTarget,
        prefixInputCount: prefixInputCount,
        context: contextString,
        rightContext: rightContext,
        profile: (serverState.config["profile"] as? String) ?? "",
        learningType: serverState.currentLearningType,
        bundledDictionaryMode: serverState.activeBundledDictionaryMode,
        experimentalMixedInput: (serverState.config["experimentalMixedInput"] as? Bool) ?? false,
        inputStyleDescription: String(describing: serverState.currentInputStyle),
        generation: serverState.pendingConsonantPrefixCacheGeneration
    )
}

@MainActor func matchPendingConsonantPrefixCache(
    composingText: ComposingText,
    previewState: (composingText: ComposingText, syntheticEndOfText: Bool),
    contextString: String,
    allowZenzai: Bool,
    useZenzai: Bool
) -> (entry: PendingConsonantPrefixCacheEntry, pendingSuffix: String)? {
    guard allowZenzai,
          useZenzai || hotPathDiagnostics.allowNonZenzaiPendingConsonantPrefixCache,
          ((serverState.config["experimentalTypoCorrection"] as? Bool) ?? false) == false,
          !previewState.syntheticEndOfText,
          let cached = serverState.pendingConsonantPrefixCache,
          !cached.candidates.isEmpty else {
        return nil
    }

    let target = composingText.convertTarget
    guard composingText.convertTargetCursorPosition == target.count,
          !target.isEmpty,
          composingText.input.count >= 2 else {
        return nil
    }

    // Measure the exact contiguous unconverted ASCII letter run at the end of `target` first.
    // This avoids scanning past consonant-terminated custom romaji rules (e.g. AZIK `kt -> こと`)
    // and rejects any multi-letter non-consonant or over-long ASCII suffix immediately.
    var targetTrailingChars: [Character] = []
    targetTrailingChars.reserveCapacity(maxPendingRomajiConsonantSuffixLength)
    var targetIndex = target.endIndex
    while targetIndex > target.startIndex {
        let prevIndex = target.index(before: targetIndex)
        let ch = target[prevIndex]
        if let ascii = ch.asciiValue, (0x41...0x5A).contains(ascii) || (0x61...0x7A).contains(ascii) {
            guard isPendingRomajiConsonantAsciiLowercase(ch),
                  targetTrailingChars.count < maxPendingRomajiConsonantSuffixLength else {
                return nil
            }
            targetTrailingChars.append(ch)
            targetIndex = prevIndex
        } else {
            break
        }
    }

    let trailingCount = targetTrailingChars.count
    guard trailingCount > 0 else {
        return nil
    }

    let pendingSuffix = String(targetTrailingChars.reversed())
    guard serverState.currentPendingRomajiConsonantPrefixes.contains(pendingSuffix) else {
        return nil
    }

    let prefixInputCount = composingText.input.count - trailingCount
    guard prefixInputCount > 0 else {
        return nil
    }

    // Verify that the last `trailingCount` input elements match `pendingSuffix` 1:1
    // under the active romaji input style (never `.direct` or mixed-input literal).
    for offset in 0..<trailingCount {
        let element = composingText.input[prefixInputCount + offset]
        let expectedChar = targetTrailingChars[trailingCount - 1 - offset]
        guard element.inputStyle == serverState.currentInputStyle,
              element.inputStyle != .direct,
              !isMixedInputLiteralStyle(element.inputStyle),
              case .character(let ch) = element.piece,
              ch == expectedChar else {
            return nil
        }
    }

    // Never skip when immediately preceded by a direct or mixed-input literal span.
    let precedingElement = composingText.input[prefixInputCount - 1]
    guard precedingElement.inputStyle != .direct,
          !isMixedInputLiteralStyle(precedingElement.inputStyle) else {
        return nil
    }

    let prefixConvertTarget = String(target[..<targetIndex])
    guard let lastPrefixChar = prefixConvertTarget.last,
          isJapaneseKanaOrProlongedMark(lastPrefixChar) else {
        return nil
    }

    let expectedKey = makePendingConsonantPrefixCacheKey(
        prefixConvertTarget: prefixConvertTarget,
        prefixInputCount: prefixInputCount,
        contextString: contextString
    )
    guard cached.key == expectedKey else {
        return nil
    }

    return (entry: cached, pendingSuffix: pendingSuffix)
}

@MainActor func canStorePendingConsonantPrefixCache(
    composingText: ComposingText,
    previewHiragana: String,
    allowZenzai: Bool,
    useZenzai: Bool
) -> Bool {
    guard allowZenzai,
          useZenzai || hotPathDiagnostics.allowNonZenzaiPendingConsonantPrefixCache,
          ((serverState.config["experimentalTypoCorrection"] as? Bool) ?? false) == false,
          composingText.convertTargetCursorPosition == composingText.convertTarget.count,
          !previewHiragana.isEmpty,
          let lastChar = previewHiragana.last,
          isJapaneseKanaOrProlongedMark(lastChar) else {
        return false
    }
    return true
}
