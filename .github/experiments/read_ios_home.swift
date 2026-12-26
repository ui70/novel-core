// Run on the macOS host. Return only the requested labels, never arbitrary OCR text.
import Foundation
import Vision

let image = URL(fileURLWithPath: CommandLine.arguments[1])
let tabs = CommandLine.arguments[2].components(separatedBy: "|")
let errors = CommandLine.arguments[3].components(separatedBy: "|")
let request = VNRecognizeTextRequest()
request.recognitionLevel = .accurate
request.recognitionLanguages = ["zh-Hans", "en-US"]
request.minimumTextHeight = 0.005
try VNImageRequestHandler(url: image, options: [:]).perform([request])

var matches = Set<String>()
for observation in request.results ?? [] {
    guard let label = observation.topCandidates(1).first else { continue }
    let text = label.string.filter { !$0.isWhitespace }
    if errors.contains(text) { matches.insert(text) }
    // Vision's origin is bottom left. Ignore book titles and feed text above the dock.
    if observation.boundingBox.midY < 0.15 {
        matches.formUnion(tabs.filter { text.contains($0) })
    }
}
FileHandle.standardOutput.write(try JSONEncoder().encode(matches.sorted()))
