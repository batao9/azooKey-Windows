import KanaKanjiConverterModule
import Foundation
import ffi

private func executableDirectoryURL() -> URL? {
    guard let executablePath = CommandLine.arguments.first, !executablePath.isEmpty else {
        return nil
    }
    return URL(filePath: executablePath).deletingLastPathComponent()
}

private let fallbackDictionaryURL =
    executableDirectoryURL()?.appendingPathComponent("Dictionary", isDirectory: true)
    ?? URL(filePath: FileManager.default.currentDirectoryPath)

@MainActor var converterDictionaryURL = fallbackDictionaryURL
@MainActor var converterBaseDictionaryURL = fallbackDictionaryURL
@MainActor var converterPreloadDictionary = false
@MainActor var converter = KanaKanjiConverter(
    dictionaryURL: fallbackDictionaryURL,
    preloadDictionary: false
)
@MainActor var composingText = ComposingText()
@MainActor var composingTextSnapshots: [ComposingText] = []
@MainActor var currentInputStyle: InputStyle = .roman2kana
@MainActor var currentRomajiInputTable: InputTable = .defaultRomanToKana
@MainActor var customRomajiTableEnabled = false
@MainActor var currentLearningType: LearningType = .inputAndOutput
@MainActor var currentLearningMemoryDirectoryURL: URL?
@MainActor var learningCandidateCache = LearningCandidateCache()
@MainActor var learningSelectionOverrides: [String: String] = [:]
@MainActor var reconversionDictionary = ReconversionDictionary()
@MainActor var emojiTextReplacerCache = EmojiTextReplacerCache()

@MainActor var execURL = URL(filePath: "")
@MainActor var config: [String : Any] = [
    "enable": false,
    "profile": "",
    "backend": "cpu",
    "experimentalTypoCorrection": false,
]
let maxUserDictionaryEntryCount = 50
let minInputCountForZenzaiCandidates = 4
let minHiraganaCountForZenzaiCandidates = 2
let zenzaiWarmupRomanInput = "nihongo"
let warmupRequestCandidatesWarningMs = 5_000
// Request exact-clause supplements only when boundary-matched candidates are sparse.
@MainActor var cursorPrefixExactClauseSupplementCandidateThreshold = 5
// Bound bulk candidate generations while retaining the current clause plus at
// most 16 prepared future clauses with more than 2x slot headroom at the
// observed high-water mark of 201 candidates per generation. Past clauses can
// outlive this ring, so their one selected candidate is pinned separately until
// the composition is cleared.
let maxLearningCandidateCacheBatchCount = 64
let maxLearningCandidateCacheSlotCount = 8_192
let maxLearningSelectionOverrideCount = 4_096
let learningSelectionOverridesFilename = "selection-overrides.json"
let backgroundWarmupPreloadsDictionary = false
let maxReconversionSurfaceCount = 128
let maxReconversionDictionarySpan = 40
let maxReconversionReadingCount = 4

@MainActor var currentRequestId: UInt64 = 0


@_silgen_name("SetRequestId")
@MainActor public func set_request_id(_ requestID: UInt64) {
    currentRequestId = requestID
}

@_silgen_name("Warmup")
@MainActor public func warmup() -> Bool {
    let snapshot = makeBackgroundWarmupSnapshot()
    let scheduled = backgroundWarmupRunner.schedule(snapshot)
    if scheduled {
        serverLog("DEBUG", "Warmup: scheduled \(snapshot.diagnosticDetails)")
    } else {
        serverLog(
            "DEBUG",
            "Warmup: skipped reason=background_warmup_in_progress \(snapshot.diagnosticDetails)"
        )
    }
    return scheduled
}

@_silgen_name("HasActiveComposition")
@MainActor public func has_active_composition() -> Bool {
    !composingText.input.isEmpty
}

@_silgen_name("InferReconversionReadings")
@MainActor public func infer_reconversion_readings(
    surface: UnsafePointer<CChar>
) -> UnsafeMutablePointer<CChar>? {
    let surfaceString = String(cString: surface)
    // This read-only inference prepares a *new* reconversion composition.
    // Unsupported selections leave the old composition and pending mode alone.
    let dictionary = pendingBundledDictionaryConfiguration?.reverse ?? reconversionDictionary
    let readings = dictionary.inferReadings(for: surfaceString)
    guard !readings.isEmpty else {
        serverLog("DEBUG", "InferReconversionReading: unsupported surfaceLength=\(surfaceString.count)")
        return nil
    }
    guard JSONSerialization.isValidJSONObject(readings),
          let data = try? JSONSerialization.data(withJSONObject: readings),
          let encodedReadings = String(data: data, encoding: .utf8) else {
        serverLog("ERROR", "InferReconversionReading: failed to encode readings")
        return nil
    }
    serverLog(
        "DEBUG",
        "InferReconversionReading: completed surfaceLength=\(surfaceString.count) readingCount=\(readings.count)"
    )
    return _strdup(encodedReadings)
}

@_silgen_name("AppendText")
@MainActor public func append_text(
    input: UnsafePointer<CChar>,
    cursorPtr: UnsafeMutablePointer<CInt>
) -> UnsafeMutablePointer<CChar> {
    discardPinnedLearningCandidatesBeforeCompositionEdit()
    let inputString = String(cString: input)
    serverLog("DEBUG", "AppendText: start inputLength=\(inputString.count) inputStyle=\(String(describing: currentInputStyle))")
    if !insertInsideMixedInputLiteral(inputString) {
        composingText.insertAtCursorPosition(inputString, inputStyle: currentInputStyle)
    }
    removeMixedInputEditingSeparators()
    normalizeMixedInputAfterEdit()

    cursorPtr.pointee = CInt(composingText.convertTargetCursorPosition)
    serverLog(
        "DEBUG",
        "AppendText: completed cursor=\(cursorPtr.pointee) hiraganaLength=\(composingText.convertTarget.count) inputCount=\(composingText.input.count)"
    )
    return _strdup(composingText.convertTarget)!
}

@_silgen_name("AppendTextDirect")
@MainActor public func append_text_direct(
    input: UnsafePointer<CChar>,
    cursorPtr: UnsafeMutablePointer<CInt>
) -> UnsafeMutablePointer<CChar> {
    discardPinnedLearningCandidatesBeforeCompositionEdit()
    invalidatePendingConsonantPrefixCache()
    let inputString = String(cString: input)
    serverLog("DEBUG", "AppendTextDirect: start inputLength=\(inputString.count)")
    composingText.insertAtCursorPosition(inputString, inputStyle: .direct)
    removeMixedInputEditingSeparators()

    cursorPtr.pointee = CInt(composingText.convertTargetCursorPosition)
    serverLog(
        "DEBUG",
        "AppendTextDirect: completed cursor=\(cursorPtr.pointee) hiraganaLength=\(composingText.convertTarget.count)"
    )
    return _strdup(composingText.convertTarget)!
}

@_silgen_name("RemoveText")
@MainActor public func remove_text(
    cursorPtr: UnsafeMutablePointer<CInt>
) -> UnsafeMutablePointer<CChar> {
    discardPinnedLearningCandidatesBeforeCompositionEdit()
    invalidatePendingConsonantPrefixCache()
    serverLog("DEBUG", "RemoveText: start")
    if !removeMixedInputLiteralBeforeCursor() {
        composingText.deleteBackwardFromCursorPosition(count: 1)
    }
    removeMixedInputEditingSeparators()
    normalizeMixedInputAfterEdit()

    cursorPtr.pointee = CInt(composingText.convertTargetCursorPosition)
    serverLog(
        "DEBUG",
        "RemoveText: completed cursor=\(cursorPtr.pointee) hiraganaLength=\(composingText.convertTarget.count) inputCount=\(composingText.input.count)"
    )
    return _strdup(composingText.convertTarget)!
}

@_silgen_name("MoveCursor")
@MainActor public func move_cursor(
    offset: Int32,
    cursorPtr: UnsafeMutablePointer<CInt>
) -> UnsafeMutablePointer<CChar> {
    invalidatePendingConsonantPrefixCache()
    serverLog("DEBUG", "MoveCursor: start offset=\(offset)")
    let cursor = composingText.moveCursorFromCursorPosition(count: Int(offset))
    serverLog("DEBUG", "MoveCursor: offset=\(offset) cursor=\(cursor)")

    cursorPtr.pointee = CInt(cursor)
    serverLog("DEBUG", "MoveCursor: completed cursor=\(cursor)")
    return _strdup(composingText.convertTarget)!
}

@_silgen_name("GetCursorPosition")
@MainActor public func get_cursor_position() -> CInt {
    CInt(clamping: composingText.convertTargetCursorPosition)
}

@_silgen_name("GetRawInput")
@MainActor public func get_raw_input() -> UnsafeMutablePointer<CChar>? {
    let characters = composingText.input.compactMap(inputCharacter)
    guard characters.count == composingText.input.count else {
        serverLog(
            "ERROR",
            "GetRawInput: failed inputCount=\(composingText.input.count) characterCount=\(characters.count)"
        )
        return nil
    }
    return _strdup(String(characters))
}

@MainActor private func clauseAdjustmentBoundaryMap(
    composingText: ComposingText
) -> [Int: Int] {
    var boundaries = composingText.inputIndexToSurfaceIndexMap()
    let independentBoundaries = boundaries.sorted { $0.key < $1.key }
    let surfaceCharacters = Array(composingText.convertTarget)

    for (start, end) in zip(independentBoundaries, independentBoundaries.dropFirst()) {
        let inputStart = start.key
        let surfaceStart = start.value
        guard end.key > inputStart + 1,
              end.value > surfaceStart + 1,
              composingText.input.indices.contains(inputStart),
              surfaceCharacters.indices.contains(surfaceStart),
              boundaries[inputStart + 1] == nil
        else {
            continue
        }

        let firstElement = composingText.input[inputStart]
        guard firstElement.inputStyle != .direct,
              !isMixedInputLiteralStyle(firstElement.inputStyle),
              let firstInput = inputCharacter(firstElement),
              asciiLowercase(firstInput) == "n",
              surfaceCharacters[surfaceStart] == "ん"
        else {
            continue
        }

        var suffixComposingText = ComposingText()
        suffixComposingText.insertAtCursorPosition(
            Array(composingText.input[(inputStart + 1) ..< end.key])
        )
        let expectedSurfaceSuffix = String(
            surfaceCharacters[(surfaceStart + 1) ..< end.value]
        )
        guard suffixComposingText.convertTarget == expectedSurfaceSuffix else {
            continue
        }

        // A single `n` is resolved only after the following romaji segment starts,
        // so the converter's independent-segment map omits the useful boundary
        // between `ん` and that following kana (for example, `nto` -> `んと`).
        boundaries[inputStart + 1] = surfaceStart + 1
    }

    return boundaries
}

@_silgen_name("AdjustClauseBoundary")
@MainActor public func adjust_clause_boundary(
    currentInputCount: Int32,
    direction: Int32,
    expectedRawInput: UnsafePointer<CChar>? = nil,
    appliedPtr: UnsafeMutablePointer<CInt>,
    adjustedInputCountPtr: UnsafeMutablePointer<CInt>,
    cursorOffsetPtr: UnsafeMutablePointer<CInt>
) -> UnsafeMutablePointer<CChar> {
    invalidatePendingConsonantPrefixCache()
    appliedPtr.pointee = 0
    adjustedInputCountPtr.pointee = currentInputCount
    cursorOffsetPtr.pointee = 0

    guard currentInputCount >= 0, direction != 0 else {
        serverLog(
            "DEBUG",
            "AdjustClauseBoundary: skipped currentInputCount=\(currentInputCount) direction=\(direction) reason=invalid_request"
        )
        return _strdup(composingText.convertTarget)!
    }

    if let expectedRawInput {
        let expected = String(cString: expectedRawInput)
        let actualCharacters = composingText.input.compactMap(inputCharacter)
        let actual = String(actualCharacters)
        guard actualCharacters.count == composingText.input.count, actual == expected else {
            serverLog(
                "ERROR",
                "AdjustClauseBoundary: skipped currentInputCount=\(currentInputCount) direction=\(direction) reason=raw_input_mismatch expectedInputCount=\(expected.count) actualInputCount=\(composingText.input.count)"
            )
            return _strdup(composingText.convertTarget)!
        }
    }

    let surfaceIndexByInputIndex = clauseAdjustmentBoundaryMap(composingText: composingText)
    let inputBoundaries = surfaceIndexByInputIndex.keys.sorted()
    guard let currentBoundaryIndex = inputBoundaries.firstIndex(of: Int(currentInputCount)),
          let currentSurfaceIndex = surfaceIndexByInputIndex[Int(currentInputCount)]
    else {
        serverLog(
            "DEBUG",
            "AdjustClauseBoundary: skipped currentInputCount=\(currentInputCount) direction=\(direction) reason=missing_input_boundary"
        )
        return _strdup(composingText.convertTarget)!
    }

    let targetBoundaryIndex = direction < 0
        ? currentBoundaryIndex - 1
        : currentBoundaryIndex + 1
    guard inputBoundaries.indices.contains(targetBoundaryIndex) else {
        serverLog(
            "DEBUG",
            "AdjustClauseBoundary: skipped currentInputCount=\(currentInputCount) direction=\(direction) reason=edge"
        )
        return _strdup(composingText.convertTarget)!
    }

    let adjustedInputCount = inputBoundaries[targetBoundaryIndex]
    guard adjustedInputCount > 0 else {
        serverLog(
            "DEBUG",
            "AdjustClauseBoundary: skipped currentInputCount=\(currentInputCount) direction=\(direction) reason=empty_current_clause"
        )
        return _strdup(composingText.convertTarget)!
    }
    guard let targetSurfaceIndex = surfaceIndexByInputIndex[adjustedInputCount] else {
        serverLog(
            "DEBUG",
            "AdjustClauseBoundary: skipped currentInputCount=\(currentInputCount) direction=\(direction) reason=missing_surface_boundary"
        )
        return _strdup(composingText.convertTarget)!
    }

    let requestedCursorOffset = targetSurfaceIndex - composingText.convertTargetCursorPosition
    let cursorOffset = composingText.moveCursorFromCursorPosition(count: requestedCursorOffset)
    guard composingText.convertTargetCursorPosition == targetSurfaceIndex else {
        let rollbackOffset = currentSurfaceIndex - composingText.convertTargetCursorPosition
        _ = composingText.moveCursorFromCursorPosition(count: rollbackOffset)
        serverLog(
            "ERROR",
            "AdjustClauseBoundary: skipped currentInputCount=\(currentInputCount) direction=\(direction) reason=cursor_clamped"
        )
        return _strdup(composingText.convertTarget)!
    }

    appliedPtr.pointee = 1
    adjustedInputCountPtr.pointee = CInt(adjustedInputCount)
    cursorOffsetPtr.pointee = CInt(cursorOffset)
    serverLog(
        "DEBUG",
        "AdjustClauseBoundary: applied currentInputCount=\(currentInputCount) adjustedInputCount=\(adjustedInputCount) direction=\(direction) currentSurfaceIndex=\(currentSurfaceIndex) targetSurfaceIndex=\(targetSurfaceIndex) cursorOffset=\(cursorOffset)"
    )
    return _strdup(composingText.convertTarget)!
}

@_silgen_name("ClearComposingTextSnapshots")
@MainActor public func clear_composing_text_snapshots() {
    composingTextSnapshots.removeAll()
    learningCandidateCache.removeAllPins()
    serverLog("DEBUG", "ClearComposingTextSnapshots: completed")
}

@_silgen_name("PushComposingTextSnapshot")
@MainActor public func push_composing_text_snapshot(selectedCandidateId: UInt64) {
    if selectedCandidateId != 0 && !pin_learning_candidate(candidateId: selectedCandidateId) {
        serverLog(
            "DEBUG",
            "PushComposingTextSnapshot: learning candidate unavailable id=\(selectedCandidateId)"
        )
    }
    composingTextSnapshots.append(composingText)
    serverLog(
        "DEBUG",
        "PushComposingTextSnapshot: completed count=\(composingTextSnapshots.count) protectedLearningCandidateSlots=\(learningCandidateCache.protectedSlotCount)"
    )
}

@_silgen_name("PopComposingTextSnapshot")
@MainActor public func pop_composing_text_snapshot(selectedCandidateId: UInt64) {
    invalidatePendingConsonantPrefixCache()
    if selectedCandidateId != 0 && !pin_learning_candidate(candidateId: selectedCandidateId) {
        serverLog(
            "DEBUG",
            "PopComposingTextSnapshot: learning candidate unavailable id=\(selectedCandidateId)"
        )
    }
    if let restored = composingTextSnapshots.popLast() {
        composingText = restored
    }
    serverLog(
        "DEBUG",
        "PopComposingTextSnapshot: completed remaining=\(composingTextSnapshots.count)"
    )
}

@_silgen_name("ClearText")
@MainActor public func clear_text() {
    resetComposingText(applyDictionaryChange: true)
}

@_silgen_name("ResetTextForRecovery")
@MainActor public func reset_text_for_recovery() {
    resetComposingText(applyDictionaryChange: false)
}

@MainActor private func resetComposingText(applyDictionaryChange: Bool) {
    let operation = applyDictionaryChange ? "ClearText" : "ResetTextForRecovery"
    serverLog("DEBUG", "\(operation): start")
    invalidatePendingConsonantPrefixCache()
    converter.stopComposition()
    composingText = ComposingText()
    composingTextSnapshots.removeAll()
    config["context"] = ""
    config["rightContext"] = ""
    clearLearningCandidateCache()
    if applyDictionaryChange { applyPendingBundledDictionaries() }
    serverLog("DEBUG", "\(operation): completed")
}

@_silgen_name("CommitLearningCandidate")
@MainActor public func commit_learning_candidate(
    candidateId: UInt64,
    commitKind: Int32
) -> Bool {
    guard currentLearningType == .inputAndOutput else {
        serverLog(
            "DEBUG",
            "CommitLearningCandidate: skipped learningType=\(currentLearningType) candidateId=\(candidateId) commitKind=\(commitKind)"
        )
        return true
    }

    guard let candidate = consumeLearningCandidate(candidateId) else {
        serverLog(
            "WARN",
            "CommitLearningCandidate: candidate not found candidateId=\(candidateId) commitKind=\(commitKind)"
        )
        return false
    }

    ensureLearningMemoryDirectoryIfNeeded()
    converter.setCompletedData(candidate)
    converter.updateLearningData(candidate)
    converter.commitUpdateLearningData()
    recordLearningSelectionOverride(candidate)
    invalidatePendingConsonantPrefixCache(bumpGeneration: true)
    serverLog(
        "DEBUG",
        "CommitLearningCandidate: completed candidateId=\(candidateId) commitKind=\(commitKind)"
    )
    return true
}

@_silgen_name("CommitLearningCandidates")
@MainActor public func commit_learning_candidates(
    candidateIds: UnsafePointer<UInt64>?,
    commitKinds: UnsafePointer<Int32>?,
    count: Int32
) -> Int32 {
    guard count >= 0, let candidateIds, let commitKinds else {
        serverLog("WARN", "CommitLearningCandidates: invalid batch count=\(count)")
        return 0
    }
    guard count > 0 else {
        return 0
    }
    guard currentLearningType == .inputAndOutput else {
        serverLog(
            "DEBUG",
            "CommitLearningCandidates: skipped learningType=\(currentLearningType) count=\(count)"
        )
        return count
    }

    var candidates: [(candidate: Candidate, candidateId: UInt64, commitKind: Int32)] = []
    candidates.reserveCapacity(Int(count))
    for index in 0..<Int(count) {
        let candidateId = candidateIds[index]
        let commitKind = commitKinds[index]
        guard let candidate = consumeLearningCandidate(candidateId) else {
            serverLog(
                "WARN",
                "CommitLearningCandidates: candidate not found candidateId=\(candidateId) commitKind=\(commitKind)"
            )
            continue
        }
        candidates.append((candidate, candidateId, commitKind))
    }
    guard !candidates.isEmpty else {
        return 0
    }

    ensureLearningMemoryDirectoryIfNeeded()
    var selectionOverrideChanged = false
    for entry in candidates {
        converter.setCompletedData(entry.candidate)
        converter.updateLearningData(entry.candidate)
        selectionOverrideChanged =
            updateLearningSelectionOverride(entry.candidate) || selectionOverrideChanged
    }
    converter.commitUpdateLearningData()
    if selectionOverrideChanged {
        saveLearningSelectionOverrides()
    }
    invalidatePendingConsonantPrefixCache(bumpGeneration: true)
    serverLog(
        "DEBUG",
        "CommitLearningCandidates: completed requestedCount=\(count) committedCount=\(candidates.count)"
    )
    return Int32(candidates.count)
}

@_silgen_name("FlushLearningSelectionOverrides")
@MainActor public func flush_learning_selection_overrides() {
    learningSelectionOverridesWriter.flush()
}

@_silgen_name("ResetLearningMemory")
@MainActor public func reset_learning_memory() -> Bool {
    learningSelectionOverridesWriter.cancelAndDrain()
    invalidatePendingConsonantPrefixCache(bumpGeneration: true)
    let resetDirectory = resetLearningMemoryDirectory()
    converter.resetMemory()
    clearLearningCandidateCache()
    learningSelectionOverrides.removeAll(keepingCapacity: false)
    serverLog("INFO", "ResetLearningMemory: completed resetDirectory=\(resetDirectory)")
    return resetDirectory
}

func to_list_pointer(_ list: [FFICandidate]) -> UnsafeMutablePointer<UnsafeMutablePointer<FFICandidate>?> {
    let pointer = UnsafeMutablePointer<UnsafeMutablePointer<FFICandidate>?>.allocate(capacity: list.count)
    guard !list.isEmpty else {
        return pointer
    }

    let candidateStorage = UnsafeMutablePointer<FFICandidate>.allocate(capacity: list.count)
    candidateStorage.initialize(from: list, count: list.count)
    for i in 0..<list.count {
        pointer.advanced(by: i).initialize(to: candidateStorage.advanced(by: i))
    }
    return pointer
}

@_silgen_name("FreeCString")
public func free_c_string(_ ptr: UnsafeMutablePointer<CChar>?) {
    guard let ptr else {
        return
    }
    free(ptr)
}

@_silgen_name("FreeCandidateList")
public func free_candidate_list(
    _ ptr: UnsafeMutablePointer<UnsafeMutablePointer<FFICandidate>?>?,
    _ length: Int32
) {
    guard let ptr else {
        return
    }

    guard length > 0 else {
        ptr.deinitialize(count: 0)
        ptr.deallocate()
        return
    }

    let count = Int(length)
    guard count > 0 else {
        ptr.deallocate()
        return
    }

    let candidateStorage = ptr[0]
    let isContiguousCandidateStorage = candidateStorage.map { storage in
        (0..<count).allSatisfy { index in
            ptr[index] == storage.advanced(by: index)
        }
    } ?? false
    for index in 0..<count {
        guard let candidatePtr = ptr[index] else {
            continue
        }

        let candidate = candidatePtr.pointee
        free(candidate.text)
        free(candidate.subtext)
        free(candidate.hiragana)
    }

    if isContiguousCandidateStorage, let candidateStorage {
        candidateStorage.deinitialize(count: count)
        candidateStorage.deallocate()
    } else {
        for index in 0..<count {
            guard let candidatePtr = ptr[index] else {
                continue
            }
            candidatePtr.deinitialize(count: 1)
            candidatePtr.deallocate()
        }
    }

    ptr.deinitialize(count: count)
    ptr.deallocate()
}

@_silgen_name("ShrinkText")
@MainActor public func shrink_text(
    offset: Int32
) -> UnsafeMutablePointer<CChar>  {
    discardPinnedLearningCandidatesBeforeCompositionEdit()
    invalidatePendingConsonantPrefixCache()
    serverLog("DEBUG", "ShrinkText: start offset=\(offset)")
    var afterComposingText = composingText
    let boundedOffset = min(max(Int(offset), 0), afterComposingText.input.count)
    let clipsLiteral = boundedOffset > 0 && boundedOffset < afterComposingText.input.count
        && isMixedInputLiteralStyle(afterComposingText.input[boundedOffset - 1].inputStyle)
        && isMixedInputLiteralStyle(afterComposingText.input[boundedOffset].inputStyle)
    afterComposingText.prefixComplete(composingCount: .inputCount(boundedOffset))
    composingText = clipsLiteral ? protectMixedInputPrefixAfterShrink(afterComposingText) : afterComposingText

    serverLog("DEBUG", "ShrinkText: completed hiraganaLength=\(composingText.convertTarget.count) inputCount=\(composingText.input.count)")
    return _strdup(composingText.convertTarget)!
}

@_silgen_name("SetContext")
@MainActor public func set_context(
    context: UnsafePointer<CChar>
) {
    setSurroundingContext(left: String(cString: context), right: "")
}

@_silgen_name("SetSurroundingContext")
@MainActor public func set_surrounding_context(context: UnsafePointer<CChar>, rightContext: UnsafePointer<CChar>) {
    setSurroundingContext(left: String(cString: context), right: String(cString: rightContext))
}

@MainActor func setSurroundingContext(left: String, right: String) {
    // Keep external context separate from composition, including cursor-prefix
    // suffixes. The converter invalidates neural prefix constraints on mode changes.
    let nextLeft = String(left.suffix(40))
    let nextRight = String(right.prefix(40))
    if (config["context"] as? String) != nextLeft || (config["rightContext"] as? String) != nextRight {
        invalidatePendingConsonantPrefixCache(bumpGeneration: true)
    }
    config["context"] = nextLeft
    config["rightContext"] = nextRight
}
