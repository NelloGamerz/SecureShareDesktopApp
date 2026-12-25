import { useState } from "react";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Label } from "@/components/ui/label";
import { RadioGroup, RadioGroupItem } from "@/components/ui/radio-group";
import { Textarea } from "@/components/ui/textarea";
import {
  MAX_DETAILS_LENGTH,
  REPORT_OPTIONS,
  UNSAFE_DETAILS_MESSAGE,
  isUnsafeDetails,
  sanitizeDetails,
  submitBugReport,
  type ReportCategory,
} from "./bug-report-api";

export function BugReportCard() {
  const [category, setCategory] = useState<ReportCategory | "">("");
  const [details, setDetails] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const [sent, setSent] = useState(false);
  const [error, setError] = useState("");

  const handleDetailsChange = (value: string) => {
    setDetails(sanitizeDetails(value));
    setError("");
    setSent(false);
  };

  const trimmedDetails = details.trim();
  const isUnsafe = isUnsafeDetails(trimmedDetails);
  // "Something else" needs the explanation; fixed categories can be sent as-is.
  const canSubmit =
    (category === "other" ? trimmedDetails.length > 0 : !!category) &&
    trimmedDetails.length <= MAX_DETAILS_LENGTH &&
    !isUnsafe;

  const handleSubmit = async () => {
    if (!category) return;
    if (isUnsafe) {
      setError(UNSAFE_DETAILS_MESSAGE);
      return;
    }
    if (trimmedDetails.length > MAX_DETAILS_LENGTH) {
      setError(`Description must be ${MAX_DETAILS_LENGTH} characters or fewer.`);
      return;
    }
    setSubmitting(true);
    setSent(false);
    setError("");
    try {
      await submitBugReport(category, trimmedDetails);
      setSent(true);
      setCategory("");
      setDetails("");
    } catch {
      // api.ts already shows the error toast.
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <Card className="max-w-2xl">
      <CardHeader>
        <CardTitle className="text-base">Report a bug</CardTitle>
        <CardDescription>
          Tell us what went wrong and we'll look into it. Details from this device are included
          automatically.
        </CardDescription>
      </CardHeader>
      <CardContent className="space-y-5">
        <RadioGroup
          value={category}
          onValueChange={(value) => setCategory(value as ReportCategory)}
          className="space-y-3"
        >
          {REPORT_OPTIONS.map((option) => (
            <label
              key={option.value}
              htmlFor={`report-${option.value}`}
              className="flex cursor-pointer items-start gap-3 rounded-md border p-3 hover:bg-muted/40"
            >
              <RadioGroupItem id={`report-${option.value}`} value={option.value} className="mt-0.5" />
              <div>
                <p className="text-sm font-medium">{option.label}</p>
                <p className="text-xs text-muted-foreground">{option.hint}</p>
              </div>
            </label>
          ))}
        </RadioGroup>

        <div className="space-y-2">
          <Label htmlFor="report-details">
            What happened?{category === "other" ? " (required)" : " (optional)"}
          </Label>
          <Textarea
            id="report-details"
            rows={5}
            value={details}
            onChange={(e) => handleDetailsChange(e.target.value)}
            placeholder="Describe what you did, what you expected, and what happened instead."
            className="resize-none overflow-hidden"
            style={{ height: "auto" }}
            ref={(el) => {
              if (!el) return;
              el.style.height = "auto";
              el.style.height = `${el.scrollHeight + el.offsetHeight - el.clientHeight}px`;
            }}
          />
          <p className="text-right text-xs text-muted-foreground">
            {details.length}/{MAX_DETAILS_LENGTH}
          </p>
          {(error || isUnsafe) && (
            <p className="text-sm text-destructive">{error || UNSAFE_DETAILS_MESSAGE}</p>
          )}
        </div>

        {sent && (
          <p className="text-sm text-green-600 dark:text-green-400">
            Thanks — your report was sent.
          </p>
        )}

        <div className="flex justify-end">
          <Button size="sm" disabled={!canSubmit || submitting} onClick={handleSubmit}>
            {submitting ? "Sending…" : "Submit report"}
          </Button>
        </div>
      </CardContent>
    </Card>
  );
}
