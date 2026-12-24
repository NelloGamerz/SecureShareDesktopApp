import { invoke } from "@tauri-apps/api/core";
import { api } from "@/lib/api";
import { getDeviceIdentifier } from "@/services/getDeviceInfo";

export type TransferConnectionType = "LAN" | "TUNNEL" | "lan" | "tunnel";

export type TransferStatus =
  | "PENDING"
  | "ACCEPTED"
  | "IN_PROGRESS"
  | "COMPLETED"
  | "FAILED"
  | "INTERRUPTED"
  | "CANCELLED"
  | "UPLOADING"
  | "DOWNLOADING"
  | "PAUSED"
  | "CONNECTING"
  | "WAITING_SENDER"
  | "HANDSHAKING";

export type TransferAction = "ACCEPT" | "REJECT" | "CANCEL" | "RESUME";

export type NetworkType = "LAN" | "REMOTE";

export interface TransferResponse {
  id: string;
  fileName: string;
  fileSize: number;
  status: TransferStatus;
  networkType: NetworkType;
  senderDeviceId: string;
  senderDeviceName: string;
  receiverDeviceId: string;
  receiverDeviceName: string;
  senderUserId: string;
  sentByMe: boolean;
  receiverUserId: string;
  createdAt: string;
  updatedAt: string;
  uploadedBytes: number;
  totalBytes: number;
  completedIn?: number | null; // seconds from start to completion
  // Live fields; the REST payload does not carry them — the transfer-progress
  // listener fills them in while a transfer is running.
  percentage?: number;
  speed?: number; // bytes per second
  eta?: number | null; // seconds remaining
}

/**
 * The contract returned by the service that authorizes and routes a transfer.
 * Keep this boundary small: backend changes should be made here, not in the UI.
 */
export interface TransferMetadata {
  transferId: string;
  receiverId: string;
  connectionType: TransferConnectionType;
  endpoint: string;
  authToken: string;
  chunkSize?: number;
  concurrency?: number;
  maxRetries?: number;
}

export interface CreateTransferInput {
  receiverId: string;
  senderDeviceIdentifier: string;
  files: {
    name: string;
    size: number;
  }[];
}

export async function createTransfer(
  input: CreateTransferInput,
): Promise<TransferMetadata> {
  const { data } = await api.post<TransferMetadata>("/transfers", input);
  return data;
}

export interface TransfersPage {
  items: TransferResponse[];
  nextCursor: string | null;
  hasMore: boolean;
}

// Statuses the control plane treats as finished. A locally recorded
// interruption must never override one of these.
const FINISHED_STATUSES = new Set<TransferStatus>([
  "COMPLETED",
  "CANCELLED",
  "FAILED",
  "INTERRUPTED",
]);

/**
 * Transfers this device stopped because the sender went silent.
 *
 * The control plane is not told to change the status, so a refetch or a
 * refresh would otherwise show an interrupted transfer as ACCEPTED again and
 * lose its Resume action.
 */
async function locallyInterrupted(): Promise<Set<string>> {
  try {
    return new Set(await invoke<string[]>("interrupted_transfers"));
  } catch {
    // An older build has no such command; the live event still covers it.
    return new Set();
  }
}

export async function getMyTransfers(cursor?: string): Promise<TransfersPage> {
  const { data } = await api.get<TransfersPage>("/transfers", {
    params: cursor ? { cursor } : undefined,
  });

  const [deviceIdentifier, interrupted] = await Promise.all([
    getDeviceIdentifier(),
    locallyInterrupted(),
  ]);

  return {
    ...data,
    items: data.items.map((transfer) => {
      // The current device is the sender only when its stored identifier
      // matches the device the backend recorded as the sender.
      const sentByMe = transfer.senderDeviceId === deviceIdentifier;

      return {
        ...transfer,

        sentByMe,

        status:
          !sentByMe &&
          interrupted.has(transfer.id) &&
          !FINISHED_STATUSES.has(transfer.status)
            ? "INTERRUPTED"
            : transfer.status,
      };
    }),
  };
}

export async function updateTransferStatus(
  transferId: string,
  action: TransferAction,
  transportManifest?: unknown,
  receivedChunks?: number,
): Promise<void> {
  await api.patch(`/transfers/${transferId}`, {
    action,
    // Always present on ACCEPT; `undefined` is dropped by JSON.stringify for
    // REJECT/CANCEL, which never probe. Never omit it here — an empty-but-valid
    // manifest is what tells the backend the receiver looked.
    transport_manifest: transportManifest,
    // Set on a receiver's RESUME so the sender can continue from what this
    // device already holds. Dropped for every other action.
    received_chunks: receivedChunks,
  });
}

/**
 * Accepts a pending transfer. The transport probe must never block accepting,
 * so a failure (or an older build without the command) still sends a valid,
 * empty manifest — the backend records "present but empty" differently from
 * "missing".
 */
export async function acceptTransfer(transferId: string): Promise<void> {
  let transportManifest: unknown;

  try {
    transportManifest = await invoke("build_transport_manifest");
  } catch {
    transportManifest = {
      manifest_version: 1,
      capabilities: {
        p2p: false,
        lan: false,
        ble: false,
        preferred_order: [],
      },
    };
  }

  return updateTransferStatus(transferId, "ACCEPT", transportManifest);
}
