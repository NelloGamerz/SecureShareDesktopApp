import * as React from "react";
import { invoke } from "@tauri-apps/api/core";
import { motion } from "framer-motion";
import {
  ArrowDownToLine,
  ArrowUpFromLine,
  // Download,
  FolderOpen,
  Loader2,
  MoreHorizontal,
  Plus,
  Check,
  X,
} from "lucide-react";
import { toast } from "sonner";

import { Button } from "@/components/ui/button";
import { Card, CardContent } from "@/components/ui/card";
import { Badge } from "@/components/ui/badge";
import { useTransferRequestStore } from "@/store/transfer-request-store";
import { useUIStore } from "@/store/ui-store";
import {
  useTransferControls,
  useTransferProgressListener,
} from "./transfers-hooks";

import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";

import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";

import { PageContainer, PageHeader } from "@/components/layout/page-header";
import { NewTransferDialog } from "./new-transfer-dialog";
import { useTransfers, useTransferAction } from "./transfers-hooks";
import { Progress } from "@/components/ui/progress";

// const statusVariant: Record<
//   string,
//   "default" | "secondary" | "success" | "destructive"
// > = {
//   COMPLETED: "success",
//   IN_PROGRESS: "secondary",
//   PENDING: "default",
//   FAILED: "destructive",
//   CANCELLED: "destructive",
// };

const statusVariant: Record<
  string,
  "default" | "secondary" | "success" | "destructive"
> = {
  PENDING: "default",
  CONNECTING: "secondary",
  WAITING_SENDER: "secondary",
  HANDSHAKING: "secondary",
  IN_PROGRESS: "secondary",
  UPLOADING: "secondary",
  DOWNLOADING: "secondary",
  COMPLETED: "success",
  FAILED: "destructive",
  INTERRUPTED: "destructive",
  CANCELLED: "destructive",
};

// States where cancelling still stops something — a sender's upload or a
// receiver's download. Terminal states have nothing left to stop.
const CANCELLABLE_STATUSES = new Set<string>([
  "ACCEPTED",
  "UPLOADING",
  "DOWNLOADING",
  "PAUSED",
  "QUEUED",
  "IN_PROGRESS",
  "CONNECTING",
  "WAITING_SENDER",
  "HANDSHAKING",
]);

function formatFileSize(size: number) {
  if (size < 1024) {
    return `${size} B`;
  }

  if (size < 1024 * 1024) {
    return `${(size / 1024).toFixed(1)} KB`;
  }

  if (size < 1024 * 1024 * 1024) {
    return `${(size / (1024 * 1024)).toFixed(1)} MB`;
  }

  return `${(size / (1024 * 1024 * 1024)).toFixed(1)} GB`;
}

function formatDuration(seconds: number) {
  if (seconds < 60) {
    return `${Math.ceil(seconds)}s`;
  }

  const minutes = Math.floor(seconds / 60);

  if (minutes < 60) {
    return `${minutes}m ${Math.round(seconds % 60)}s`;
  }

  return `${Math.floor(minutes / 60)}h ${minutes % 60}m`;
}

const preparingStatus: Record<string, string> = {
  CONNECTING: "Connecting...",
  WAITING_SENDER: "Waiting for sender...",
  HANDSHAKING: "Establishing secure connection...",
};

function IndeterminateProgress() {
  return (
    <div className="relative h-1.5 w-full overflow-hidden rounded-full bg-muted">
      <div className="absolute h-full w-1/3 animate-indeterminate rounded-full bg-primary" />
    </div>
  );
}

export function TransfersPage() {
  // const [isNewTransferOpen, setIsNewTransferOpen] = React.useState(false);

  // const { data: transfers = [], isLoading, isError } = useTransfers();

  const [isNewTransferOpen, setIsNewTransferOpen] = React.useState(false);

  const requests = useTransferRequestStore((state) => state.requests);

  const removeRequest = useTransferRequestStore((state) => state.removeRequest);

  // Auto-accepted transfers go straight to the main list; there is nothing to
  // accept here.
  const autoAccept = useUIStore((state) => state.autoAcceptTransfers);

  const uniqueRequests = React.useMemo(() => {
    return Array.from(
      new Map(requests.map((request) => [request.id, request])).values(),
    );
  }, [requests]);

  // const removeRequest = useTransferRequestStore((state) => state.removeRequest);
  useTransferProgressListener();

  const {
    transfers,
    isLoading,
    isError,
    hasMore,
    isFetchingMore,
    fetchMore,
  } = useTransfers();

  const loadMoreRef = React.useRef<HTMLTableRowElement | null>(null);

  React.useEffect(() => {
    const node = loadMoreRef.current;

    // The sentinel unmounts once there is nothing left to fetch.
    if (!node || !hasMore) return;

    const observer = new IntersectionObserver(
      ([entry]) => {
        // isFetchingMore is the duplicate-request guard.
        if (entry.isIntersecting && !isFetchingMore) void fetchMore();
      },
      { rootMargin: "200px" },
    );

    observer.observe(node);

    return () => observer.disconnect();
  }, [hasMore, isFetchingMore, fetchMore]);

  const transferAction = useTransferAction();
  const controls = useTransferControls();

  const handleTransferAction = (
    transferId: string,
    action: "ACCEPT" | "REJECT" | "CANCEL" | "RESUME",
    requestId?: string,
  ) => {
    transferAction.mutate(
      {
        transferId,
        action,
      },
      {
        // Answered requests leave the pending list; the invalidated transfers
        // query picks up the new state in the main table.
        onSuccess: () => {
          if (requestId) removeRequest(requestId);
        },
      },
    );
  };

  const handleAcceptAll = () => {
    uniqueRequests.forEach((request) => {
      handleTransferAction(
        request.transfer_id,
        "ACCEPT",
        request.transfer_id,
      );
    });
  };

  // The Rust side resolves the download location and shows the file there.
  // Whatever went wrong, the toast stays a plain "File not available" — the
  // path is not something to surface.
  const handleOpenFile = async (fileName: string) => {
    try {
      await invoke("open_received_file", { fileName });
    } catch {
      toast.error("File not available");
    }
  };

  return (
    <PageContainer>
      <PageHeader
        title="Transfers"
        description="Track every file moving in and out of your organization."
        actions={
          <Button size="sm" onClick={() => setIsNewTransferOpen(true)}>
            <Plus className="h-4 w-4" />
            New transfer
          </Button>
        }
      />

      {!autoAccept && uniqueRequests.length > 0 && (
        <Card className="mb-4">
          <CardContent className="space-y-3 p-4">
            <div className="flex items-center justify-between">
              <h3 className="text-sm font-semibold">
                Incoming transfer requests
              </h3>

              {uniqueRequests.length > 1 && (
                <Button
                  size="sm"
                  disabled={transferAction.isPending}
                  onClick={handleAcceptAll}
                >
                  <Check className="mr-1 h-4 w-4" />
                  Accept all
                </Button>
              )}
            </div>

            {uniqueRequests.map((request) => (
              <div
                key={request.id}
                className="flex items-center justify-between rounded-lg border border-primary/40 bg-primary/5 p-3"
              >
                <div className="flex items-center gap-3">
                  <div className="flex h-9 w-9 items-center justify-center rounded-lg bg-primary/10">
                    <ArrowDownToLine className="h-4 w-4 text-primary" />
                  </div>

                  <div>
                    <div className="flex items-center gap-2">
                      <p className="text-sm font-medium">{request.file_name}</p>

                      <Badge variant="default" className="text-[10px]">
                        New
                      </Badge>
                    </div>

                    <p className="text-xs text-muted-foreground">
                      {formatFileSize(request.file_size)}
                    </p>
                  </div>
                </div>

                <div className="flex gap-2">
                  <Button
                    size="sm"
                    onClick={() => {
                      handleTransferAction(
                        request.transfer_id,
                        "ACCEPT",
                        request.transfer_id,
                      );
                    }}
                  >
                    <Check className="mr-1 h-4 w-4" />
                    Accept
                  </Button>

                  <Button
                    size="sm"
                    variant="destructive"
                    onClick={() => {
                      handleTransferAction(
                        request.transfer_id,
                        "REJECT",
                        request.transfer_id,
                      );
                    }}
                  >
                    <X className="mr-1 h-4 w-4" />
                    Reject
                  </Button>
                </div>
              </div>
            ))}
          </CardContent>
        </Card>
      )}

      <Card>
        <CardContent className="p-0">
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead className="w-[360px]">File</TableHead>

                <TableHead className="hidden md:table-cell">
                  Direction
                </TableHead>

                <TableHead className="hidden lg:table-cell">Device</TableHead>

                <TableHead className="hidden lg:table-cell">Network</TableHead>

                <TableHead>Status</TableHead>

                <TableHead className="hidden sm:table-cell">Date</TableHead>

                <TableHead className="w-10" />
              </TableRow>
            </TableHeader>

            <TableBody>
              {isLoading && (
                <TableRow>
                  <TableCell colSpan={7} className="py-10 text-center">
                    <Loader2 className="mx-auto h-5 w-5 animate-spin text-muted-foreground" />
                  </TableCell>
                </TableRow>
              )}

              {isError && transfers.length === 0 && (
                <TableRow>
                  <TableCell
                    colSpan={7}
                    className="py-10 text-center text-destructive"
                  >
                    Failed to load transfers
                  </TableCell>
                </TableRow>
              )}

              {!isLoading &&
                transfers.map((t, i) => {
                  const progress =
                    t.totalBytes > 0
                      ? (t.uploadedBytes / t.totalBytes) * 100
                      : 0;

                  const isPreparing =
                    t.status === "CONNECTING" ||
                    t.status === "WAITING_SENDER" ||
                    t.status === "HANDSHAKING";

                  // const showProgress =
                  //   t.status === "UPLOADING" ||
                  //   t.status === "DOWNLOADING" ||
                  //   t.status === "IN_PROGRESS";

                  const showProgress =
                    isPreparing ||
                    t.status === "UPLOADING" ||
                    t.status === "DOWNLOADING" ||
                    t.status === "IN_PROGRESS";

                  const elapsedSeconds =
                    (new Date(t.updatedAt).getTime() -
                      new Date(t.createdAt).getTime()) /
                    1000;

                  return (
                    <motion.tr
                      key={t.id}
                      initial={{ opacity: 0 }}
                      animate={{ opacity: 1 }}
                      transition={{ delay: i * 0.03 }}
                      className="group"
                    >
                      <TableCell>
                        <div className="flex items-start gap-3">
                          <div className="mt-0.5 flex h-9 w-9 shrink-0 items-center justify-center rounded-lg bg-muted">
                            {t.sentByMe ? (
                              <ArrowUpFromLine className="h-4 w-4 text-muted-foreground" />
                            ) : (
                              <ArrowDownToLine className="h-4 w-4 text-muted-foreground" />
                            )}
                          </div>

                          <div className="min-w-0 flex-1">
                            <p className="truncate text-sm font-medium">
                              {t.fileName}
                            </p>

                            <p className="text-xs text-muted-foreground">
                              {formatFileSize(t.fileSize)}
                            </p>

                            {/* {showProgress && (
                              <div className="mt-3 space-y-1.5">
                                <Progress value={progress} className="h-1.5" />

                                <div className="flex items-center justify-between text-[11px] text-muted-foreground">
                                  <span>
                                    {formatFileSize(t.uploadedBytes)} /{" "}
                                    {formatFileSize(t.totalBytes)}
                                  </span>

                                  <span>{Math.round(progress)}%</span>
                                </div>
                              </div>
                            )} */}
                            {showProgress && (
                              <div className="mt-3 space-y-1.5">
                                {isPreparing ? (
                                  <>
                                    <IndeterminateProgress />

                                    <div className="flex items-center justify-between text-[11px] text-muted-foreground">
                                      <span>
                                        {preparingStatus[t.status] ??
                                          "Preparing transfer..."}
                                      </span>

                                      <span className="animate-pulse">•••</span>
                                    </div>
                                  </>
                                ) : (
                                  <>
                                    <Progress
                                      value={progress}
                                      className="h-1.5"
                                    />

                                    <div className="flex items-center justify-between text-[11px] text-muted-foreground">
                                      <span>
                                        {formatFileSize(t.uploadedBytes)} /{" "}
                                        {formatFileSize(t.totalBytes)}
                                      </span>

                                      <span>{Math.round(progress)}%</span>
                                    </div>

                                    {typeof t.speed === "number" &&
                                      t.speed > 0 && (
                                        <div className="flex items-center justify-between text-[11px] text-muted-foreground">
                                          <span>{formatFileSize(t.speed)}/s</span>

                                          <span>
                                            {t.eta != null
                                              ? `${formatDuration(t.eta)} left`
                                              : "estimating…"}
                                          </span>
                                        </div>
                                      )}
                                  </>
                                )}
                              </div>
                            )}
                          </div>
                        </div>
                      </TableCell>

                      <TableCell className="hidden md:table-cell">
                        <span className="text-sm text-muted-foreground">
                          {t.sentByMe ? "Sent" : "Received"}
                        </span>
                      </TableCell>

                      <TableCell className="hidden lg:table-cell">
                        <span className="text-sm text-muted-foreground">
                          {t.sentByMe
                            ? `To: ${t.receiverDeviceName}`
                            : `From: ${t.senderDeviceName}`}
                        </span>
                      </TableCell>

                      <TableCell className="hidden lg:table-cell">
                        <span className="text-sm text-muted-foreground">
                          {t.networkType}
                        </span>
                      </TableCell>

                      <TableCell>
                        <Badge variant={statusVariant[t.status] ?? "default"}>
                          {t.status}
                        </Badge>
                      </TableCell>

                      <TableCell className="hidden sm:table-cell">
                        <span className="text-sm text-muted-foreground">
                          {new Date(t.createdAt).toLocaleString()}
                        </span>

                        {t.status === "COMPLETED" && elapsedSeconds > 0 && (
                          <span className="block text-[11px] text-muted-foreground">
                            Completed in {formatDuration(elapsedSeconds)}
                          </span>
                        )}
                      </TableCell>

                      <TableCell>
                        <DropdownMenu>
                          <DropdownMenuTrigger asChild>
                            <Button
                              variant="ghost"
                              size="icon"
                              className="h-8 w-8 opacity-0 transition-opacity group-hover:opacity-100"
                            >
                              <MoreHorizontal className="h-4 w-4" />
                            </Button>
                          </DropdownMenuTrigger>

                          <DropdownMenuContent align="end">
                            {/* <DropdownMenuItem>
                              <Download className="mr-2 h-4 w-4" />
                              Download
                            </DropdownMenuItem> */}

                            {/* {!t.sentByMe && t.status === "PENDING" && (
                              <>
                                <DropdownMenuItem>
                                  <Check className="mr-2 h-4 w-4 text-green-600" />
                                  Accept
                                </DropdownMenuItem>

                                <DropdownMenuItem className="text-destructive">
                                  <X className="mr-2 h-4 w-4" />
                                  Reject
                                </DropdownMenuItem>
                              </>
                            )} */}
                            {t.senderDeviceId != t.receiverDeviceId &&
                              t.status === "PENDING" && (
                                <>
                                  <DropdownMenuItem
                                    onClick={() => {
                                      console.log("Accept transfer:", t.id);

                                      handleTransferAction(t.id, "ACCEPT");
                                    }}
                                  >
                                    <Check className="mr-2 h-4 w-4 text-green-600" />
                                    Accept
                                  </DropdownMenuItem>

                                  <DropdownMenuItem
                                    className="text-destructive"
                                    onClick={() => {
                                      console.log("Reject transfer:", t.id);

                                      handleTransferAction(t.id, "REJECT");
                                    }}
                                  >
                                    <X className="mr-2 h-4 w-4" />
                                    Reject
                                  </DropdownMenuItem>
                                </>
                              )}

                            {!t.sentByMe && t.status === "COMPLETED" && (
                              <DropdownMenuItem
                                onClick={() => handleOpenFile(t.fileName)}
                              >
                                <FolderOpen className="mr-2 h-4 w-4" />
                                Open file location
                              </DropdownMenuItem>
                            )}

                            {t.status === "UPLOADING" && (
                              <DropdownMenuItem
                                onClick={() =>
                                  controls.mutate({
                                    transferId: t.id,
                                    action: "PAUSE",
                                  })
                                }
                              >
                                Pause
                              </DropdownMenuItem>
                            )}

                            {t.status === "PAUSED" && (
                              <DropdownMenuItem
                                onClick={() =>
                                  controls.mutate({
                                    transferId: t.id,
                                    action: "RESUME",
                                  })
                                }
                              >
                                Resume
                              </DropdownMenuItem>
                            )}

                            {((t.sentByMe &&
                              (t.status === "PENDING" ||
                                t.status === "INTERRUPTED")) ||
                              CANCELLABLE_STATUSES.has(t.status)) && (
                              <DropdownMenuItem
                                className="text-destructive"
                                onClick={() =>
                                  handleTransferAction(t.id, "CANCEL")
                                }
                              >
                                <X className="mr-2 h-4 w-4" />
                                Cancel
                              </DropdownMenuItem>
                            )}

                            {/*
                              ACCEPTED is what the control plane keeps showing
                              when the sender's app closes before the receiver
                              ever got a chunk: the receiver has no local
                              download to stall-detect, so it can never report
                              INTERRUPTED. Offering Resume lets the receiver
                              recover from that state.
                            */}
                            {!t.sentByMe &&
                              (t.status === "INTERRUPTED" ||
                                t.status === "ACCEPTED") && (
                                <DropdownMenuItem
                                  onClick={() =>
                                    handleTransferAction(t.id, "RESUME")
                                  }
                                >
                                  Resume
                                </DropdownMenuItem>
                              )}

                            {t.status === "FAILED" && (
                              <DropdownMenuItem>Retry</DropdownMenuItem>
                            )}
                          </DropdownMenuContent>
                        </DropdownMenu>
                      </TableCell>
                    </motion.tr>
                  );
                })}

              {!isLoading && !isError && transfers.length === 0 && (
                <TableRow>
                  <TableCell
                    colSpan={7}
                    className="py-10 text-center text-muted-foreground"
                  >
                    No transfers found
                  </TableCell>
                </TableRow>
              )}

              {isFetchingMore && (
                <TableRow>
                  <TableCell colSpan={7} className="py-4 text-center">
                    <Loader2 className="mx-auto h-4 w-4 animate-spin text-muted-foreground" />
                  </TableCell>
                </TableRow>
              )}

              {hasMore && !isFetchingMore && (
                <TableRow ref={loadMoreRef}>
                  <TableCell colSpan={7} className="h-0 p-0" />
                </TableRow>
              )}
            </TableBody>
          </Table>
        </CardContent>
      </Card>

      <NewTransferDialog
        open={isNewTransferOpen}
        onOpenChange={setIsNewTransferOpen}
      />
    </PageContainer>
  );
}
