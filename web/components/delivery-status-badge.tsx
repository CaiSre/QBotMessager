import { Badge } from "@/components/ui/badge";
import { deliveryStatusTone, type StatusTone } from "@/lib/format";

const TONE_CLASSES: Record<StatusTone, string> = {
  success:
    "bg-emerald-600/10 text-emerald-700 dark:bg-emerald-500/15 dark:text-emerald-400",
  warning:
    "bg-amber-500/15 text-amber-800 dark:bg-amber-400/15 dark:text-amber-300",
  danger:
    "bg-destructive/10 text-destructive dark:bg-destructive/20 dark:text-destructive",
  info: "bg-sky-500/10 text-sky-700 dark:bg-sky-400/15 dark:text-sky-300",
  muted: "border-border text-muted-foreground",
};

/** delivery/leg/target 共用状态徽标；unconfirmed 固定使用黄色，避免误判为失败。 */
export function DeliveryStatusBadge({
  status,
  label,
}: {
  status: string;
  label: string;
}) {
  const tone = deliveryStatusTone(status);
  return (
    <Badge className={TONE_CLASSES[tone]} variant={tone === "muted" ? "outline" : "secondary"}>
      {label}
    </Badge>
  );
}
