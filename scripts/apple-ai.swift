import Foundation
#if canImport(FoundationModels) && arch(arm64)
import FoundationModels
#endif

struct GenerateRequest: Decodable {
    let instructions: String?
    let prompt: String
}

struct AvailabilityResponse: Encodable {
    let available: Bool
    let reason: String?
}

struct GenerateResponse: Encodable {
    let text: String?
    let error: String?
    let message: String?
}

func emit<T: Encodable>(_ value: T) {
    let encoder = JSONEncoder()
    if let data = try? encoder.encode(value), let text = String(data: data, encoding: .utf8) {
        print(text)
    }
}

#if canImport(FoundationModels) && arch(arm64)
@available(macOS 26.0, *)
func checkAvailability() -> AvailabilityResponse {
    switch SystemLanguageModel.default.availability {
    case .available:
        return AvailabilityResponse(available: true, reason: nil)
    case .unavailable(let reason):
        switch reason {
        case .deviceNotEligible:
            return AvailabilityResponse(available: false, reason: "deviceNotEligible")
        case .appleIntelligenceNotEnabled:
            return AvailabilityResponse(available: false, reason: "appleIntelligenceNotEnabled")
        case .modelNotReady:
            return AvailabilityResponse(available: false, reason: "modelNotReady")
        @unknown default:
            return AvailabilityResponse(available: false, reason: "unavailable")
        }
    @unknown default:
        return AvailabilityResponse(available: false, reason: "unavailable")
    }
}

@available(macOS 26.0, *)
func runGenerate(_ req: GenerateRequest) async -> GenerateResponse {
    let avail = checkAvailability()
    if !avail.available {
        return GenerateResponse(text: nil, error: avail.reason ?? "unavailable", message: "Apple Intelligence is unavailable")
    }
    let instructions = (req.instructions ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
    let session = instructions.isEmpty
        ? LanguageModelSession()
        : LanguageModelSession(instructions: instructions)
    do {
        let response = try await session.respond(to: req.prompt)
        return GenerateResponse(text: response.content, error: nil, message: nil)
    } catch let err as LanguageModelSession.GenerationError {
        switch err {
        case .exceededContextWindowSize:
            return GenerateResponse(text: nil, error: "exceededContextWindowSize", message: err.localizedDescription)
        case .guardrailViolation:
            return GenerateResponse(text: nil, error: "guardrailViolation", message: err.localizedDescription)
        case .assetsUnavailable:
            return GenerateResponse(text: nil, error: "modelNotReady", message: err.localizedDescription)
        case .unsupportedLanguageOrLocale:
            return GenerateResponse(text: nil, error: "unsupportedLanguageOrLocale", message: err.localizedDescription)
        default:
            if String(describing: err).contains("refusal") {
                return GenerateResponse(text: nil, error: "guardrailViolation", message: err.localizedDescription)
            }
            return GenerateResponse(text: nil, error: "generationError", message: err.localizedDescription)
        }
    } catch {
        let desc = String(describing: error)
        if desc.contains("contextSizeExceeded") || desc.contains("exceededContextWindowSize") {
            return GenerateResponse(text: nil, error: "exceededContextWindowSize", message: error.localizedDescription)
        }
        if desc.contains("guardrailViolation") || desc.contains("refusal") {
            return GenerateResponse(text: nil, error: "guardrailViolation", message: error.localizedDescription)
        }
        if desc.contains("assetsUnavailable") || desc.contains("modelNotReady") {
            return GenerateResponse(text: nil, error: "modelNotReady", message: error.localizedDescription)
        }
        if desc.contains("unsupportedLanguageOrLocale") {
            return GenerateResponse(text: nil, error: "unsupportedLanguageOrLocale", message: error.localizedDescription)
        }
        return GenerateResponse(text: nil, error: "generationError", message: error.localizedDescription)
    }
}
#endif

@main
struct AppleAIHelper {
    static func main() async {
        let cmd = CommandLine.arguments.dropFirst().first ?? "availability"
        if cmd == "availability" {
            #if canImport(FoundationModels) && arch(arm64)
            if #available(macOS 26.0, *) {
                emit(checkAvailability())
                return
            }
            #endif
            #if arch(x86_64)
            emit(AvailabilityResponse(available: false, reason: "deviceNotEligible"))
            #else
            emit(AvailabilityResponse(available: false, reason: "osTooOld"))
            #endif
            return
        }
        if cmd == "generate" {
            let input = FileHandle.standardInput.readDataToEndOfFile()
            guard let req = try? JSONDecoder().decode(GenerateRequest.self, from: input) else {
                emit(GenerateResponse(text: nil, error: "invalidRequest", message: "invalid JSON request"))
                exit(2)
            }
            #if canImport(FoundationModels) && arch(arm64)
            if #available(macOS 26.0, *) {
                let res = await runGenerate(req)
                emit(res)
                if res.error != nil {
                    exit(1)
                }
                return
            }
            #endif
            #if arch(x86_64)
            emit(GenerateResponse(text: nil, error: "deviceNotEligible", message: "Needs Apple silicon"))
            #else
            emit(GenerateResponse(text: nil, error: "osTooOld", message: "Needs macOS 26 or later"))
            #endif
            exit(1)
        }
        emit(GenerateResponse(text: nil, error: "invalidCommand", message: "unknown command"))
        exit(2)
    }
}
