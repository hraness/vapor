// VaporAppCore.swift — Zero-codegen Swift wrapper over `libvapor_app_core.a` (`vapor_app_core.h`)
// Compatible with macOS (`VaporMacCore`, `VaporApp`), iOS (`VaporIOS`), and Linux (`swift:6.0-jammy`).

import Foundation
import CVaporAppCore

public final class VaporCoreClient: @unchecked Sendable {
    private let handle: OpaquePointer

    public init?(dbPath: String? = nil, deviceId: String = "swift-surface") {
        let created: OpaquePointer? = deviceId.withCString { devPtr in
            if let dbPath {
                return dbPath.withCString { pathPtr in
                    vapor_core_new(pathPtr, devPtr)
                }
            } else {
                return vapor_core_new(nil, devPtr)
            }
        }
        guard let created else { return nil }
        self.handle = created
    }

    deinit {
        vapor_core_free(handle)
    }

    @discardableResult
    public func applySnapshotJSON(_ json: String) -> Bool {
        json.withCString { vapor_core_apply_snapshot_json(handle, $0) }
    }

    @discardableResult
    public func applyEventJSON(_ json: String) -> Bool {
        json.withCString { vapor_core_apply_event_json(handle, $0) }
    }

    @discardableResult
    public func setTasksJSON(_ json: String) -> Bool {
        json.withCString { vapor_core_set_tasks_json(handle, $0) }
    }

    public func setSearchQuery(_ query: String) {
        _ = query.withCString { vapor_core_set_search_query(handle, $0) }
    }

    public func presentSessionsJSON(viewportWidthPt: Float) -> String {
        guard let raw = vapor_core_present_sessions_json(handle, viewportWidthPt) else {
            return "{}"
        }
        defer { vapor_core_string_free(raw) }
        return String(cString: raw)
    }

    public func evaluateSlotJSON(slotId: String, entityJSON: String, defaultNodeJSON: String = #"{"kind":"default_slot"}"#) -> String {
        slotId.withCString { sPtr in
            entityJSON.withCString { ePtr in
                defaultNodeJSON.withCString { dPtr in
                    guard let raw = vapor_core_evaluate_slot_json(handle, sPtr, ePtr, dPtr) else {
                        return defaultNodeJSON
                    }
                    defer { vapor_core_string_free(raw) }
                    return String(cString: raw)
                }
            }
        }
    }

    public func evaluatePageJSON(pageId: String, stateJSON: String) -> String {
        pageId.withCString { pPtr in
            stateJSON.withCString { sPtr in
                guard let raw = vapor_core_evaluate_page_json(handle, pPtr, sPtr) else {
                    return "{}"
                }
                defer { vapor_core_string_free(raw) }
                return String(cString: raw)
            }
        }
    }

    public func registerTypeScriptPlugin(id: String, source: String) -> String {
        id.withCString { idPtr in
            source.withCString { srcPtr in
                guard let raw = vapor_core_register_ts_plugin(handle, idPtr, srcPtr) else {
                    return #"{"ok":false}"#
                }
                defer { vapor_core_string_free(raw) }
                return String(cString: raw)
            }
        }
    }

    public static func resolveKeyJSON(_ keyStrokeJSON: String) -> String {
        keyStrokeJSON.withCString { ptr in
            guard let raw = vapor_core_resolve_key_json(ptr) else {
                return #"{"intent":"noop"}"#
            }
            defer { vapor_core_string_free(raw) }
            return String(cString: raw)
        }
    }

    public static func generateProceduralIconPNG(seedText: String, accentHex: String? = nil, sizePx: UInt32 = 128) -> Data? {
        var outLen: Int = 0
        let ptr: UnsafeMutablePointer<UInt8>? = seedText.withCString { seedPtr in
            if let accentHex {
                return accentHex.withCString { accPtr in
                    vapor_core_generate_procedural_icon_png(seedPtr, accPtr, sizePx, &outLen)
                }
            } else {
                return vapor_core_generate_procedural_icon_png(seedPtr, nil, sizePx, &outLen)
            }
        }
        guard let ptr, outLen > 0 else { return nil }
        defer { vapor_core_bytes_free(ptr, outLen) }
        return Data(bytes: ptr, count: outLen)
    }
}
