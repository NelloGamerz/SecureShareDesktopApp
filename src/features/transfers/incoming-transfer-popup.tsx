import { useMemo, useState } from "react";
import { AnimatePresence, motion } from "framer-motion";
import { ArrowDownToLine, Check, X } from "lucide-react";
import { toast } from "sonner";

import { Button } from "@/components/ui/button";
import { useNotificationStore } from "@/store/notification-store";
import { useTransferRequestStore } from "@/store/transfer-request-store";
import { useUIStore } from "@/store/ui-store";
import { useTransferAction, useTransfers } from "./transfers-hooks";

interface PendingItem {
  id: string;
  fileName: string;
  fileSize: number;
}

function formatFileSize(size: number) {
  if (size < 1024) return `${size} B`;
  if (size < 1024 * 1024) return `${(size / 1024).toFixed(1)} KB`;
  if (size < 1024 * 1024 * 1024) {
    return `${(size / (1024 * 1024)).toFixed(1)} MB`;
  }
  return `${(size / (1024 * 1024 * 1024)).toFixed(1)} GB`;
}

/**
 * Bottom-right prompt for every pending incoming transfer — including the
 * files in a multi-file send whose transfer-request event never reached the
 * store, which are only visible as PENDING rows in the transfers list.
 */
export function IncomingTransferPopup() {
  const autoAccept = useUIStore((s) => s.autoAcceptTransfers);
  const requests = useTransferRequestStore((s) => s.requests);
  const removeRequest = useTransferRequestStore((s) => s.removeRequest);
  const { transfers } = useTransfers(!autoAccept);
  const transferAction = useTransferAction();

  // Answered rows leave immediately; the transfers refetch follows.
  const [dismissed, setDismissed] = useState<Set<string>>(new Set());

  const items = useMemo(() => {
    const byId = new Map<string, PendingItem>();

    for (const t of transfers) {
      if (
        !t.sentByMe &&
        t.status === "PENDING" &&
        t.senderDeviceId !== t.receiverDeviceId
      ) {
        byId.set(t.id, {
          id: t.id,
          fileName: t.fileName,
          fileSize: t.fileSize,
        });
      }
    }

    for (const r of requests) {
      if (!r.transfer_id) continue;
      const existing = byId.get(r.transfer_id);
      byId.set(r.transfer_id, {
        id: r.transfer_id,
        fileName: r.file_name || existing?.fileName || "Unknown file",
        fileSize: r.file_size || existing?.fileSize || 0,
      });
    }

    return [...byId.values()].filter((item) => !dismissed.has(item.id));
  }, [transfers, requests, dismissed]);

  if (autoAccept) return null;

  const handleAction = (id: string, action: "ACCEPT" | "REJECT") => {
    transferAction.mutate(
      { transferId: id, action },
      {
        onSuccess: () => {
          removeRequest(id);
          useNotificationStore.getState().markTransferRead(id);
          setDismissed((s) => new Set(s).add(id));
        },
        onError: () => {
          toast.error(
            action === "ACCEPT"
              ? "Failed to accept transfer"
              : "Failed to decline transfer",
          );
        },
      },
    );
  };

  return (
    <div className="pointer-events-none fixed bottom-4 right-4 z-50 flex w-[22rem] max-w-[calc(100vw-2rem)] flex-col gap-2">
      <AnimatePresence initial={false}>
        {items.map((item) => {
          const busy =
            transferAction.isPending &&
            transferAction.variables?.transferId === item.id;

          return (
            <motion.div
              key={item.id}
              layout
              initial={{ opacity: 0, x: 48 }}
              animate={{ opacity: 1, x: 0 }}
              exit={{ opacity: 0, x: 48 }}
              transition={{ duration: 0.2 }}
              className="pointer-events-auto flex items-center gap-3 rounded-lg border bg-background p-3 shadow-lg"
            >
              <div className="flex h-9 w-9 shrink-0 items-center justify-center rounded-lg bg-primary/10">
                <ArrowDownToLine className="h-4 w-4 text-primary" />
              </div>

              <div className="min-w-0 flex-1">
                <p className="truncate text-sm font-medium">{item.fileName}</p>
                <p className="text-xs text-muted-foreground">
                  {formatFileSize(item.fileSize)}
                </p>
              </div>

              <div className="flex shrink-0 gap-1.5">
                <Button
                  size="sm"
                  disabled={busy}
                  aria-label={`Accept ${item.fileName}`}
                  onClick={() => handleAction(item.id, "ACCEPT")}
                >
                  <Check className="h-4 w-4" />
                </Button>
                <Button
                  size="sm"
                  variant="destructive"
                  disabled={busy}
                  aria-label={`Decline ${item.fileName}`}
                  onClick={() => handleAction(item.id, "REJECT")}
                >
                  <X className="h-4 w-4" />
                </Button>
              </div>
            </motion.div>
          );
        })}
      </AnimatePresence>
    </div>
  );
}
