export function OwnerCell({ name, email }: { name: string; email: string }) {
  const trimmedName = name.trim();
  const trimmedEmail = email.trim();
  const primary = trimmedName || trimmedEmail.split("@")[0] || "—";

  return (
    <span className="text-sm" title={trimmedEmail || undefined}>
      {primary}
    </span>
  );
}
