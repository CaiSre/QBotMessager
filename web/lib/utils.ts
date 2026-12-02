// `cn` 是 package.json 中的真实依赖（shadcn 官方类名合并包）；基础组件直接
// 从 "cn" 导入。此处保留再导出，兼容已有的 `@/lib/utils` 导入。
export { cn } from "cn";
