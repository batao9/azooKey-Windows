import Foundation
import KanaKanjiConverterModule

struct ReconversionDictionaryEntry: Equatable {
    let reading: String
    let score: Float
}

struct ReconversionDictionary {
    private static let magic = Array("AZR2".utf8)
    private var data = Data()
    private(set) var recordCount = 0
    private(set) var userWordsByReading: [String: [DicdataElement]] = [:]
    private var userEntries: [String: [ReconversionDictionaryEntry]] = [:]

    mutating func load(from dictionaryURL: URL) throws {
        let url = dictionaryURL
            .appendingPathComponent("Reverse", isDirectory: true)
            .appendingPathComponent("reverse-v2.bin", isDirectory: false)
        let loaded = try Data(contentsOf: url, options: [.mappedIfSafe])
        guard loaded.count >= 12,
              Array(loaded.prefix(4)) == Self.magic else {
            throw CocoaError(.fileReadCorruptFile)
        }
        let count = Int(Self.readUInt32LE(loaded, at: 4))
        let headerEnd = 8 + (count + 1) * 4
        guard count > 0, headerEnd <= loaded.count,
              Int(Self.readUInt32LE(loaded, at: 8)) == headerEnd,
              Int(Self.readUInt32LE(loaded, at: 8 + count * 4)) == loaded.count else {
            throw CocoaError(.fileReadCorruptFile)
        }
        data = loaded
        recordCount = count
    }

    mutating func replaceUserEntries(_ dictionaryEntries: [DicdataElement]) {
        userWordsByReading = Dictionary(grouping: dictionaryEntries, by: \.ruby)
        userEntries = Dictionary(grouping: dictionaryEntries, by: \.word).mapValues { entries in
            Dictionary(
                entries.map {
                    ($0.ruby, ReconversionDictionaryEntry(reading: $0.ruby, score: -4))
                },
                uniquingKeysWith: { first, _ in first }
            ).values.sorted { $0.reading < $1.reading }
        }
    }

    func inferReadings(
        for surface: String,
        limit: Int = maxReconversionReadingCount
    ) -> [String] {
        let characters = Array(surface)
        guard !characters.isEmpty,
              characters.count <= maxReconversionSurfaceCount,
              limit > 0 else {
            return []
        }

        let exactEntries = entries(for: surface)
        if !exactEntries.isEmpty {
            return exactEntries
                .sorted {
                    if $0.score != $1.score {
                        return $0.score > $1.score
                    }
                    return $0.reading < $1.reading
                }
                .prefix(limit)
                .map(\.reading)
        }

        struct Path {
            var score: Float
            var reading: String
        }

        var paths: [[Path]] = Array(repeating: [], count: characters.count + 1)
        paths[0] = [Path(score: 0, reading: "")]
        func insert(_ candidate: Path, at index: Int) {
            if let existing = paths[index].firstIndex(where: { $0.reading == candidate.reading }) {
                if candidate.score > paths[index][existing].score {
                    paths[index][existing] = candidate
                }
            } else {
                paths[index].append(candidate)
            }
            paths[index].sort {
                if $0.score != $1.score {
                    return $0.score > $1.score
                }
                return $0.reading < $1.reading
            }
            if paths[index].count > limit {
                paths[index].removeLast(paths[index].count - limit)
            }
        }

        for start in characters.indices {
            guard !paths[start].isEmpty else {
                continue
            }

            let sourcePaths = paths[start]
            for path in sourcePaths {
                if Self.canPassThrough(characters[start]) {
                    insert(
                        Path(
                            score: path.score - 0.05,
                            reading: path.reading + Self.normalizedLiteral(characters[start])
                        ),
                        at: start + 1
                    )
                }

                let upperBound = min(characters.count, start + maxReconversionDictionarySpan)
                guard start < upperBound else {
                    continue
                }
                var word = ""
                for end in (start + 1)...upperBound {
                    word.append(characters[end - 1])
                    for entry in entries(for: word) {
                        insert(
                            Path(
                                score: path.score + entry.score - 0.2,
                                reading: path.reading + entry.reading
                            ),
                            at: end
                        )
                    }
                }
            }
        }
        return paths[characters.count].map(\.reading)
    }

    private static func canPassThrough(_ character: Character) -> Bool {
        !character.unicodeScalars.contains { scalar in
            switch scalar.value {
            case 0x3005...0x3007, 0x303b,
                 0x3400...0x4dbf, 0x4e00...0x9fff, 0xf900...0xfaff,
                 0x20000...0x2fa1f:
                return true
            default:
                return false
            }
        }
    }

    private static func normalizedLiteral(_ character: Character) -> String {
        hiraganaToKatakana(String(character))
    }

    private func entries(for surface: String) -> [ReconversionDictionaryEntry] {
        var result = userEntries[surface] ?? []
        guard recordCount > 0 else {
            return result
        }
        let target = Array(surface.utf8)
        var lowerBound = 0
        var upperBound = recordCount
        while lowerBound < upperBound {
            let middle = lowerBound + (upperBound - lowerBound) / 2
            guard let record = record(at: middle) else {
                return result
            }
            let comparison = compareBytes(record.surface, target)
            if comparison < 0 {
                lowerBound = middle + 1
            } else {
                upperBound = middle
            }
        }
        var index = lowerBound
        while index < recordCount, let record = record(at: index), compareBytes(record.surface, target) == 0 {
            let reading = String(decoding: record.reading, as: UTF8.self)
            if !result.contains(where: { $0.reading == reading }) {
                result.append(ReconversionDictionaryEntry(reading: reading, score: record.score))
            }
            index += 1
        }
        return result
    }

    private func record(at index: Int) -> (surface: Data.SubSequence, reading: Data.SubSequence, score: Float)? {
        guard (0..<recordCount).contains(index) else {
            return nil
        }
        let start = Int(Self.readUInt32LE(data, at: 8 + index * 4))
        let end = Int(Self.readUInt32LE(data, at: 8 + (index + 1) * 4))
        guard start >= 8 + (recordCount + 1) * 4,
              end >= start + 8,
              end <= data.count else {
            return nil
        }
        let surfaceLength = Int(Self.readUInt16LE(data, at: start))
        let readingLength = Int(Self.readUInt16LE(data, at: start + 2))
        let surfaceStart = start + 8
        let readingStart = surfaceStart + surfaceLength
        guard readingStart + readingLength == end else {
            return nil
        }
        return (
            data[surfaceStart..<readingStart],
            data[readingStart..<end],
            Self.readFloat32LE(data, at: start + 4)
        )
    }

    private func compareBytes(_ left: Data.SubSequence, _ right: [UInt8]) -> Int {
        let commonCount = min(left.count, right.count)
        for index in 0..<commonCount {
            let leftByte = left[left.startIndex + index]
            let rightByte = right[index]
            if leftByte != rightByte {
                return leftByte < rightByte ? -1 : 1
            }
        }
        if left.count == right.count {
            return 0
        }
        return left.count < right.count ? -1 : 1
    }

    private static func readUInt16LE(_ data: Data, at offset: Int) -> UInt16 {
        UInt16(data[data.startIndex + offset])
            | (UInt16(data[data.startIndex + offset + 1]) << 8)
    }

    private static func readUInt32LE(_ data: Data, at offset: Int) -> UInt32 {
        UInt32(data[data.startIndex + offset])
            | (UInt32(data[data.startIndex + offset + 1]) << 8)
            | (UInt32(data[data.startIndex + offset + 2]) << 16)
            | (UInt32(data[data.startIndex + offset + 3]) << 24)
    }

    private static func readFloat32LE(_ data: Data, at offset: Int) -> Float {
        Float(bitPattern: readUInt32LE(data, at: offset))
    }
}
