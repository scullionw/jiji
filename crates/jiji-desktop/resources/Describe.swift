// Optional bundled helper. Stdin carries only the prompt shown to the
// user, never paths to a repository. The caller enforces a time limit.
import Foundation
#if canImport(FoundationModels)
import FoundationModels

@available(macOS 26.0, *)
@Generable
struct Suggestion {
    @Guide(description: "One concise imperative title explaining the behavior change in fewer than 72 characters. No markdown.")
    let title: String
    @Guide(description: "One short sentence about a significant detail if necessary. Omit for a simple change. No code, lists or patch excerpts.")
    let explanation: String?
}
#endif

@main
struct Describe {
    static func main() async {
        #if canImport(FoundationModels)
        if #available(macOS 26.0, *),
           SystemLanguageModel.default.isAvailable {
            if CommandLine.arguments.contains("--check") { return }
            let data = FileHandle.standardInput.readDataToEndOfFile()
            guard !data.isEmpty, data.count <= 8192, let prompt = String(data: data, encoding: .utf8)
                else { exit(64) }
            do {
                let session = LanguageModelSession()
                #if compiler(>=6.4)
                let options = GenerationOptions(samplingMode: .greedy, maximumResponseTokens: 180)
                #else
                let options = GenerationOptions(sampling: .greedy, maximumResponseTokens: 180)
                #endif
                let answer = try await session.respond(
                    to: prompt, generating: Suggestion.self,
                    options: options
                ).content
                guard let title = answer.title.split(whereSeparator: { $0.isNewline }).first
                    else { exit(70) }
                print(title)
                if let body = answer.explanation?.trimmingCharacters(in: .whitespacesAndNewlines),
                   !body.isEmpty, body != title, !body.contains("\n"), !body.contains("```") {
                    print()
                    print(body)
                }
                return
            } catch {
                // Avoid printing input or model details on failure.
                exit(70)
            }
        }
        #endif
        exit(69)
    }
}
