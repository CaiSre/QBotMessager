"use client";

import { useState } from "react";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Card,
  CardAction,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Field, FieldGroup, FieldLabel } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import {
  ConfirmDialog,
  CopyButton,
  EmptyHint,
  ErrorAlert,
  PageHeader,
  SuccessAlert,
} from "@/components/ui";
import { ListPagination } from "@/components/pagination";
import { PageState } from "@/components/page-state";
import { SelectField, type SelectOption } from "@/components/select-field";
import { StepUpDialog } from "@/components/security/step-up-dialog";
import { useConfirm } from "@/hooks/use-confirm";
import { useStepUp } from "@/hooks/use-step-up";
import { api, messageOf } from "@/lib/api";
import { formatDateTime, parseUtcDateTime } from "@/lib/format";
import { useApi } from "@/lib/hooks";
import { isAdminOrOwner, isOwner, useMe, useRefreshMe } from "@/lib/me";
import { invalidateApiCache } from "@/lib/swr";
import {
  ROLE_LABELS,
  type InviteCreated,
  type InvitePage,
  type Role,
  type UserPage,
  type UserRow,
} from "@/lib/types";
import { canDeleteUser } from "@/lib/users";

const PAGE_SIZE = 20;
const USER_LIST_PATH = "/api/admin/users";
const INVITE_LIST_PATH = "/api/admin/invites";

const ROLE_OPTIONS: SelectOption<Role>[] = [
  { value: "user", label: ROLE_LABELS.user },
  { value: "admin", label: ROLE_LABELS.admin },
];

const STATUS_OPTIONS: SelectOption[] = [
  { value: "active", label: "正常" },
  { value: "disabled", label: "停用" },
];

export default function UsersPage() {
  const me = useMe();
  const refreshMe = useRefreshMe();
  const adminOrOwner = isAdminOrOwner(me.role);
  const owner = isOwner(me.role);
  const [userPage, setUserPage] = useState(1);
  const [invitePage, setInvitePage] = useState(1);
  const users = useApi<UserPage>(
    adminOrOwner ? `${USER_LIST_PATH}?page=${userPage}&page_size=${PAGE_SIZE}` : null,
  );
  const invites = useApi<InvitePage>(
    adminOrOwner ? `${INVITE_LIST_PATH}?page=${invitePage}&page_size=${PAGE_SIZE}` : null,
  );

  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);

  const [editing, setEditing] = useState<UserRow | null>(null);
  const [editName, setEditName] = useState("");
  const [editRole, setEditRole] = useState<Role>("user");
  const [editStatus, setEditStatus] = useState("active");

  const [inviteOpen, setInviteOpen] = useState(false);
  const [inviteEmail, setInviteEmail] = useState("");
  const [inviteUses, setInviteUses] = useState("1");
  const [inviteDays, setInviteDays] = useState("7");

  const confirmDialog = useConfirm(setError);
  const stepUp = useStepUp();

  const userList = users.data?.items ?? [];
  const inviteList = invites.data?.items ?? [];

  const canEditUser = (user: UserRow) =>
    owner || user.id === me.id || user.role === "user";

  function openEdit(user: UserRow) {
    setEditing(user);
    setEditName(user.name);
    setEditRole(user.role);
    setEditStatus(user.status);
    setError(null);
  }

  async function saveUser(event: React.FormEvent) {
    event.preventDefault();
    if (!editing) return;
    setSaving(true);
    setError(null);
    try {
      const self = editing.id === me.id;
      const body: { name: string; role?: Role; status?: string } = {
        name: editName.trim(),
      };
      // 自己只提交用户名；管理员不能提交 role 字段，只可修改普通用户的状态。
      if (!self) {
        if (owner) body.role = editRole === "owner" ? "user" : editRole;
        body.status = editStatus;
      }
      await stepUp.withStepUp(() =>
        api(`/api/admin/users/${editing.id}`, {
          method: "PATCH",
          body,
        }),
      );
      setEditing(null);
      if (self) {
        await Promise.all([users.reload(), refreshMe()]);
      } else {
        await users.reload();
      }
    } catch (err) {
      setError(messageOf(err));
    } finally {
      setSaving(false);
    }
  }

  async function createInvite(event: React.FormEvent) {
    event.preventDefault();
    setSaving(true);
    setError(null);
    setNotice(null);
    try {
      const result = await stepUp.withStepUp(() =>
        api<InviteCreated>("/api/admin/invites", {
          method: "POST",
          body: {
            email: inviteEmail.trim() || null,
            max_uses: Number(inviteUses) || 1,
            expires_in_days: Number(inviteDays) || 7,
          },
        }),
      );
      setInviteOpen(false);
      setNotice(`邀请码已生成：${result.code}`);
      setInvitePage(1);
      await invalidateApiCache([INVITE_LIST_PATH]);
    } catch (err) {
      setError(messageOf(err));
    } finally {
      setSaving(false);
    }
  }

  function deleteUser(user: UserRow) {
    setNotice(null);
    const label = user.name || user.email;
    confirmDialog.ask({
      title: "删除用户",
      description: `确定删除用户「${label}」（${user.email}）吗？该操作不可恢复，将一并删除其历史投递记录、登录凭据与相关审计记录；若该用户名下仍有通道、投递账号或接收人，需先清理后才能删除。`,
      confirmLabel: "确认删除",
      action: async () => {
        await stepUp.withStepUp(() =>
          api(`/api/admin/users/${user.id}`, { method: "DELETE" }),
        );
        setNotice(`已删除用户 ${label}`);
        if (userList.length === 1 && userPage > 1) {
          setUserPage(userPage - 1);
        }
        await invalidateApiCache([USER_LIST_PATH]);
      },
    });
  }

  function transferOwnership(user: UserRow) {
    setNotice(null);
    confirmDialog.ask({
      title: "转让所有权",
      description: `转让后「${user.name || user.email}」将成为唯一所有者，你将降为管理员，操作立即生效。`,
      confirmLabel: "转让所有权",
      action: async () => {
        await stepUp.withStepUp(() =>
          api("/api/admin/owner/transfer", {
            method: "POST",
            body: { user_id: user.id },
          }),
        );
        setNotice(`所有权已转让给 ${user.name || user.email}`);
        await Promise.all([users.reload(), refreshMe()]);
      },
    });
  }

  if (!adminOrOwner) {
    return (
      <div>
        <PageHeader title="用户管理" description="管理用户账号与邀请码" />
        <EmptyHint>仅管理员与所有者可访问。</EmptyHint>
      </div>
    );
  }

  return (
    <div>
      <PageHeader title="用户管理" description="管理用户账号与邀请码" />
      <ErrorAlert message={error ?? users.error ?? invites.error} />
      <SuccessAlert message={notice} />

      <div className="flex flex-col gap-6">
        <Card>
          <CardHeader>
            <CardTitle>用户</CardTitle>
            <CardDescription>所有者可调整所有账号的角色与状态；管理员可管理普通用户</CardDescription>
          </CardHeader>
          <CardContent>
            <PageState
              empty={userList.length === 0}
              emptyText="暂无用户"
              loading={users.loading}
            >
              <Table stackOnMobile>
                <TableHeader>
                  <TableRow>
                    <TableHead>用户</TableHead>
                    <TableHead>角色</TableHead>
                    <TableHead>状态</TableHead>
                    <TableHead>最近登录</TableHead>
                    <TableHead>操作</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {userList.map((user) => (
                    <TableRow key={user.id}>
                      <TableCell data-label="用户">
                        <div>
                          <p className="text-sm font-medium">
                            {user.name || user.email.split("@")[0]}
                            {user.id === me.id ? (
                              <span className="ml-2 text-sm text-muted-foreground">（我）</span>
                            ) : null}
                          </p>
                          <p className="text-sm text-muted-foreground">{user.email}</p>
                        </div>
                      </TableCell>
                      <TableCell data-label="角色">
                        <Badge variant={user.role === "owner" ? "default" : "secondary"}>
                          {ROLE_LABELS[user.role]}
                        </Badge>
                      </TableCell>
                      <TableCell data-label="状态">
                        {user.status === "active" ? (
                          <Badge className="bg-emerald-600/10 text-emerald-700 dark:bg-emerald-500/15 dark:text-emerald-400">
                            正常
                          </Badge>
                        ) : (
                          <Badge variant="outline">停用</Badge>
                        )}
                      </TableCell>
                      <TableCell data-label="最近登录">{formatDateTime(user.last_login_at)}</TableCell>
                      <TableCell data-label="操作">
                        <div className="flex flex-wrap items-center gap-1">
                          {canEditUser(user) ? (
                            <Button size="sm" variant="ghost" onClick={() => openEdit(user)}>
                              编辑
                            </Button>
                          ) : null}
                          {canDeleteUser(me, user) ? (
                            <Button
                              size="sm"
                              variant="destructive"
                              onClick={() => deleteUser(user)}
                            >
                              删除
                            </Button>
                          ) : null}
                          {owner && user.role === "admin" && user.status === "active" ? (
                            <Button
                              size="sm"
                              variant="ghost"
                              onClick={() => transferOwnership(user)}
                            >
                              转让所有权
                            </Button>
                          ) : null}
                        </div>
                      </TableCell>
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            </PageState>
            <ListPagination
              disabled={users.loading}
              page={userPage}
              pageSize={users.data?.page_size ?? PAGE_SIZE}
              total={users.data?.total ?? 0}
              onPageChange={setUserPage}
            />
          </CardContent>
        </Card>

        <Card>
          <CardHeader>
            <CardTitle>邀请码</CardTitle>
            <CardDescription>
              注册入口需在「安全设置」中开启后，受邀人才能注册
            </CardDescription>
            <CardAction>
              <Button
                size="sm"
                onClick={() => {
                  setInviteEmail("");
                  setInviteUses("1");
                  setInviteDays("7");
                  setError(null);
                  setInviteOpen(true);
                }}
              >
                生成邀请码
              </Button>
            </CardAction>
          </CardHeader>
          <CardContent>
            <PageState
              empty={inviteList.length === 0}
              emptyText="还没有邀请码"
              loading={invites.loading}
            >
              <Table stackOnMobile>
                <TableHeader>
                  <TableRow>
                    <TableHead>邀请码</TableHead>
                    <TableHead>限定邮箱</TableHead>
                    <TableHead>使用情况</TableHead>
                    <TableHead>过期时间</TableHead>
                    <TableHead>状态</TableHead>
                    <TableHead>操作</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {inviteList.map((invite) => {
                    const expiresAt = parseUtcDateTime(invite.expires_at);
                    const expired = expiresAt !== null && expiresAt < new Date();
                    const exhausted = invite.used_count >= invite.max_uses;
                    const disabled = invite.revoked || expired || exhausted;
                    return (
                      <TableRow key={invite.id}>
                        <TableCell data-label="邀请码">
                          <div className="flex items-center gap-1">
                            <code className="text-sm">{invite.code}</code>
                            <CopyButton value={invite.code} />
                          </div>
                        </TableCell>
                        <TableCell data-label="限定邮箱">{invite.email ?? "不限"}</TableCell>
                        <TableCell data-label="使用情况">
                          {invite.used_count} / {invite.max_uses}
                        </TableCell>
                        <TableCell data-label="过期时间">{formatDateTime(invite.expires_at)}</TableCell>
                        <TableCell data-label="状态">
                          <Badge variant={disabled ? "outline" : "default"}>
                            {invite.revoked
                              ? "已作废"
                              : expired
                                ? "已过期"
                                : exhausted
                                  ? "已用尽"
                                  : "可用"}
                          </Badge>
                        </TableCell>
                        <TableCell data-label="操作">
                          {invite.revoked ? null : (
                            <Button
                              size="sm"
                              variant="ghost"
                              onClick={() =>
                                confirmDialog.ask({
                                  title: "作废邀请码",
                                  description: "作废后该邀请码无法再用于注册。",
                                  action: async () => {
                                    await stepUp.withStepUp(() =>
                                      api(`/api/admin/invites/${invite.id}`, {
                                        method: "DELETE",
                                      }),
                                    );
                                    await invites.reload();
                                  },
                                })
                              }
                            >
                              作废
                            </Button>
                          )}
                        </TableCell>
                      </TableRow>
                    );
                  })}
                </TableBody>
              </Table>
            </PageState>
            <ListPagination
              disabled={invites.loading}
              page={invitePage}
              pageSize={invites.data?.page_size ?? PAGE_SIZE}
              total={invites.data?.total ?? 0}
              onPageChange={setInvitePage}
            />
          </CardContent>
        </Card>
      </div>

      <Dialog open={editing !== null} onOpenChange={(open) => !open && setEditing(null)}>
        <DialogContent className="sm:max-w-md">
          <DialogHeader>
            <DialogTitle>编辑用户</DialogTitle>
          </DialogHeader>
          <form onSubmit={saveUser}>
            <FieldGroup className="gap-4">
              <p className="text-sm font-medium">{editing?.email}</p>
              <Field>
                <FieldLabel htmlFor="user-name">用户名</FieldLabel>
                <Input
                  id="user-name"
                  value={editName}
                  onChange={(event) => setEditName(event.target.value)}
                />
              </Field>
              {editing?.role === "owner" ? (
                <Field>
                  <FieldLabel htmlFor="user-role">角色</FieldLabel>
                  <Input disabled id="user-role" readOnly value={ROLE_LABELS.owner} />
                </Field>
              ) : (
                <SelectField<Role>
                  {...(editing && editing.id !== me.id && !owner
                    ? { description: "仅所有者可任免管理员" }
                    : {})}
                  disabled={!owner || editing?.id === me.id}
                  id="user-role"
                  label="角色"
                  options={ROLE_OPTIONS}
                  value={editRole === "owner" ? "user" : editRole}
                  onChange={setEditRole}
                />
              )}
              <SelectField
                disabled={editing?.id === me.id}
                id="user-status"
                label="账号状态"
                options={STATUS_OPTIONS}
                value={editStatus}
                onChange={setEditStatus}
              />
              {editing && editing.id === me.id ? (
                <p className="text-sm text-muted-foreground">
                  不能修改自己的角色与账号状态，仅可修改用户名。
                </p>
              ) : null}
              <div className="flex justify-end gap-2">
                <Button type="button" variant="outline" onClick={() => setEditing(null)}>
                  取消
                </Button>
                <Button disabled={saving} type="submit">
                  {saving ? "保存中…" : "保存"}
                </Button>
              </div>
            </FieldGroup>
          </form>
        </DialogContent>
      </Dialog>

      <Dialog open={inviteOpen} onOpenChange={setInviteOpen}>
        <DialogContent className="sm:max-w-md">
          <DialogHeader>
            <DialogTitle>生成邀请码</DialogTitle>
          </DialogHeader>
          <form onSubmit={createInvite}>
            <FieldGroup className="gap-4">
              <p className="text-sm text-muted-foreground">受邀人注册后角色为普通用户。</p>
              <Field>
                <FieldLabel htmlFor="invite-email">限定邮箱</FieldLabel>
                <Input
                  id="invite-email"
                  placeholder="留空表示不限邮箱"
                  type="email"
                  value={inviteEmail}
                  onChange={(event) => setInviteEmail(event.target.value)}
                />
              </Field>
              <div className="grid grid-cols-2 gap-3">
                <Field>
                  <FieldLabel htmlFor="invite-uses">可用次数</FieldLabel>
                  <Input
                    id="invite-uses"
                    min="1"
                    type="number"
                    value={inviteUses}
                    onChange={(event) => setInviteUses(event.target.value)}
                  />
                </Field>
                <Field>
                  <FieldLabel htmlFor="invite-days">有效天数</FieldLabel>
                  <Input
                    id="invite-days"
                    min="1"
                    type="number"
                    value={inviteDays}
                    onChange={(event) => setInviteDays(event.target.value)}
                  />
                </Field>
              </div>
              <div className="flex justify-end gap-2">
                <Button type="button" variant="outline" onClick={() => setInviteOpen(false)}>
                  取消
                </Button>
                <Button disabled={saving} type="submit">
                  {saving ? "生成中…" : "生成"}
                </Button>
              </div>
            </FieldGroup>
          </form>
        </DialogContent>
      </Dialog>

      <StepUpDialog {...stepUp.dialogProps} />
      <ConfirmDialog {...confirmDialog.dialogProps} />
    </div>
  );
}
