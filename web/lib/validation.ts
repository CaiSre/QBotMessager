// 与后端 services/users.rs 的 is_valid_email 保持一致（单个 @、两端非空且无空白、域内有点号），避免提交后才拿到 422。
const EMAIL_RE = /^[^@\s]+@[^@\s]+\.[^@\s]+$/;

export function isEmail(value: string): boolean {
  return EMAIL_RE.test(value.trim());
}
