"use client";

import {
  Pagination,
  PaginationContent,
  PaginationEllipsis,
  PaginationItem,
  PaginationLink,
  PaginationNext,
  PaginationPrevious,
} from "@/components/ui/pagination";

/** 最多 7 个页码位，超出部分用省略号折叠。 */
function pageWindow(current: number, total: number): (number | "gap-start" | "gap-end")[] {
  if (total <= 7) return Array.from({ length: total }, (_, index) => index + 1);
  const start = Math.max(2, Math.min(current - 1, total - 3));
  const end = Math.min(total - 1, Math.max(current + 1, 4));
  const items: (number | "gap-start" | "gap-end")[] = [1];
  if (start > 2) items.push("gap-start");
  for (let value = start; value <= end; value += 1) items.push(value);
  if (end < total - 1) items.push("gap-end");
  items.push(total);
  return items;
}

/**
 * 列表页共享分页条：总数、当前页与页码导航。
 *
 * 与后端 `page`/`page_size` 分页约定一致，页码由调用方持有。
 */
export function ListPagination({
  page,
  pageSize,
  total,
  disabled = false,
  onPageChange,
}: {
  page: number;
  pageSize: number;
  total: number;
  disabled?: boolean;
  onPageChange: (page: number) => void;
}) {
  const totalPages = Math.max(1, Math.ceil(total / pageSize));
  const currentPage = Math.min(Math.max(1, page), totalPages);

  function goTo(next: number) {
    if (disabled || next < 1 || next > totalPages || next === currentPage) return;
    onPageChange(next);
  }

  return (
    <div
      className={`@container mt-4 flex shrink-0 flex-wrap items-center justify-between gap-3 ${
        disabled ? "opacity-60" : ""
      }`}
    >
      <p className="text-sm text-muted-foreground">
        共 {total} 条 · 第 {currentPage} / {totalPages} 页
      </p>
      <Pagination aria-label="分页" className="mx-0 w-auto">
        <PaginationContent>
          <PaginationItem>
            <PaginationPrevious
              aria-disabled={currentPage <= 1 || disabled}
              aria-label="上一页"
              className={currentPage <= 1 || disabled ? "pointer-events-none opacity-50" : undefined}
              href="#"
              text="上一页"
              onClick={(event) => {
                event.preventDefault();
                goTo(currentPage - 1);
              }}
            />
          </PaginationItem>
          {pageWindow(currentPage, totalPages).map((item) =>
            typeof item === "number" ? (
              <PaginationItem className={item === currentPage ? undefined : "hidden @lg:block"} key={item}>
                <PaginationLink
                  aria-disabled={disabled || item === currentPage}
                  aria-label={`第 ${item} 页`}
                  href="#"
                  isActive={item === currentPage}
                  onClick={(event) => {
                    event.preventDefault();
                    goTo(item);
                  }}
                >
                  {item}
                </PaginationLink>
              </PaginationItem>
            ) : (
              <PaginationItem className="hidden @lg:block" key={item}>
                <PaginationEllipsis />
              </PaginationItem>
            ),
          )}
          <PaginationItem>
            <PaginationNext
              aria-disabled={currentPage >= totalPages || disabled}
              aria-label="下一页"
              className={currentPage >= totalPages || disabled ? "pointer-events-none opacity-50" : undefined}
              href="#"
              text="下一页"
              onClick={(event) => {
                event.preventDefault();
                goTo(currentPage + 1);
              }}
            />
          </PaginationItem>
        </PaginationContent>
      </Pagination>
    </div>
  );
}
