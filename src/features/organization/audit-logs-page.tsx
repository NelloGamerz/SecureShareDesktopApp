import { useState } from "react";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent } from "@/components/ui/card";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { PageContainer, PageHeader } from "@/components/layout/page-header";
import { formatBytes, formatRelativeTime } from "@/lib/format";
import { useMembers, useAuditLogs } from "./organization-hooks";
import {
  AUDIT_ACTIONS,
  type AuditAction,
  type AuditLog,
} from "./organization-api";

const ALL = "ALL";

const ACTION_LABELS: Record<AuditAction, string> = {
  INVITATION_SENT: "Invitation sent",
  INVITATION_ACCEPTED: "Invitation accepted",
  INVITATION_DECLINED: "Invitation declined",
  INVITATION_CANCELLED: "Invitation cancelled",
  MEMBER_REMOVED: "Member removed",
  TRANSFER_CREATED: "Transfer created",
  TRANSFER_ACCEPTED: "Transfer accepted",
  TRANSFER_REJECTED: "Transfer rejected",
  TRANSFER_CANCELLED: "Transfer cancelled",
  TRANSFER_COMPLETED: "Transfer completed",
  TRANSFER_FAILED: "Transfer failed",
};

function formatSize(value?: string): string | undefined {
  if (!value) return undefined;
  const bytes = Number(value);
  return Number.isFinite(bytes) && bytes >= 0 ? formatBytes(bytes) : undefined;
}

function detailParts(log: AuditLog): string[] {
  const m = log.metadata;
  const route =
    log.fromDeviceName || log.toDeviceName
      ? `${log.fromDeviceName ?? "Unknown"} → ${log.toDeviceName ?? "Unknown"}`
      : undefined;

  switch (log.action) {
    case "INVITATION_SENT":
    case "INVITATION_ACCEPTED":
    case "INVITATION_DECLINED":
    case "MEMBER_REMOVED":
      return [m.email, m.role].filter(Boolean);
    case "INVITATION_CANCELLED":
      return [m.email].filter(Boolean);
    case "TRANSFER_CREATED":
      return [m.fileName, formatSize(m.fileSize), route].filter(Boolean) as string[];
    case "TRANSFER_ACCEPTED":
    case "TRANSFER_COMPLETED":
      return [formatSize(m.fileSize), route].filter(Boolean) as string[];
    case "TRANSFER_FAILED":
      return [m.reason, route].filter(Boolean) as string[];
    case "TRANSFER_REJECTED":
    case "TRANSFER_CANCELLED":
      return route ? [route] : [];
  }
}

function formatOccurredAt(iso: string): string {
  const date = new Date(iso);
  return Number.isNaN(date.getTime()) ? iso : date.toLocaleString();
}

export function AuditLogsPage() {
  const [action, setAction] = useState<string>(ALL);
  const [actor, setActor] = useState<string>(ALL);

  const filters = {
    action: action === ALL ? undefined : (action as AuditAction),
    actor: actor === ALL ? undefined : actor,
  };

  const {
    data,
    isLoading,
    isError,
    error,
    refetch,
    fetchNextPage,
    hasNextPage,
    isFetchingNextPage,
  } = useAuditLogs(filters);
  const { data: members = [] } = useMembers();

  const logs = data?.pages.flatMap((page) => page.items) ?? [];
  const hasFilters = action !== ALL || actor !== ALL;

  return (
    <PageContainer>
      <PageHeader
        title="Audit Logs"
        description="A record of member and transfer activity in your organization."
      />

      <div className="mb-4 flex flex-wrap items-center gap-3">
        <Select value={action} onValueChange={setAction}>
          <SelectTrigger className="w-56">
            <SelectValue placeholder="All actions" />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value={ALL}>All actions</SelectItem>
            {AUDIT_ACTIONS.map((value) => (
              <SelectItem key={value} value={value}>
                {ACTION_LABELS[value]}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>

        <Select value={actor} onValueChange={setActor}>
          <SelectTrigger className="w-56">
            <SelectValue placeholder="All actors" />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value={ALL}>All actors</SelectItem>
            {members.map((member) => (
              <SelectItem key={member.id} value={member.id}>
                {member.name || member.email}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      </div>

      <Card>
        <CardContent className="p-0">
          {isLoading ? (
            <div className="space-y-3 p-6">
              {Array.from({ length: 6 }).map((_, i) => (
                <Skeleton key={i} className="h-12 w-full" />
              ))}
            </div>
          ) : isError ? (
            <div className="flex flex-col items-center justify-center py-16 text-center">
              <p className="text-sm text-muted-foreground">
                {error instanceof Error
                  ? error.message
                  : "Failed to load audit logs."}
              </p>
              <Button
                variant="outline"
                size="sm"
                className="mt-4"
                onClick={() => refetch()}
              >
                Try again
              </Button>
            </div>
          ) : logs.length === 0 ? (
            <p className="px-6 py-12 text-center text-sm text-muted-foreground">
              {hasFilters
                ? "No audit logs match these filters."
                : "No audit logs yet."}
            </p>
          ) : (
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>Action</TableHead>
                  <TableHead>Actor</TableHead>
                  <TableHead>Details</TableHead>
                  <TableHead className="text-right">When</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {logs.map((log) => (
                  <TableRow key={log.id}>
                    <TableCell className="font-medium">
                      {ACTION_LABELS[log.action] ?? log.action}
                    </TableCell>
                    <TableCell>
                      <div className="flex items-center gap-2">
                        <span>{log.actorName ?? log.actorId}</span>
                        {log.actorRole && (
                          <Badge variant="secondary">{log.actorRole}</Badge>
                        )}
                      </div>
                    </TableCell>
                    <TableCell>
                      <div className="flex flex-col gap-0.5">
                        {detailParts(log).map((part, i) => (
                          <span key={i} className={i === 0 ? "" : "text-xs text-muted-foreground"}>
                            {part}
                          </span>
                        ))}
                        {detailParts(log).length === 0 && log.targetLabel && (
                          <span>{log.targetLabel}</span>
                        )}
                      </div>
                    </TableCell>
                    <TableCell className="text-right text-muted-foreground">
                      <span title={formatOccurredAt(log.occurredAt)}>
                        {formatRelativeTime(log.occurredAt)}
                      </span>
                    </TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          )}
        </CardContent>
      </Card>

      {hasNextPage && (
        <div className="mt-4 flex justify-center">
          <Button
            variant="outline"
            size="sm"
            onClick={() => fetchNextPage()}
            disabled={isFetchingNextPage}
          >
            {isFetchingNextPage ? "Loading…" : "Load more"}
          </Button>
        </div>
      )}
    </PageContainer>
  );
}
