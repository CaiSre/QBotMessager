"use client";

import { useId } from "react";

import {
  Field,
  FieldDescription,
  FieldError,
  FieldLabel,
} from "@/components/ui/field";
import {
  Select,
  SelectContent,
  SelectGroup,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";

export type SelectOption<T extends string = string> = {
  value: T;
  label: string;
};

/**
 * 带 label、占位符、错误态与 a11y 关联的受控 Select 字段。
 *
 * 基于 `components/ui/select` 的 shadcn 封装；`value`/`onChange` 共用同一
 * 字符串字面量类型，避免调用方额外断言。
 */
export function SelectField<T extends string = string>({
  id,
  label,
  value,
  options,
  onChange,
  placeholder,
  disabled = false,
  error,
  description,
  className,
}: {
  id?: string;
  label: string;
  value: T;
  options: readonly SelectOption<T>[];
  onChange: (value: T) => void;
  placeholder?: string;
  disabled?: boolean;
  error?: string;
  description?: string;
  className?: string;
}) {
  const generatedId = useId();
  const selectId = id ?? `select-${generatedId}`;
  const descriptionId = description ? `${selectId}-description` : undefined;
  const errorId = error ? `${selectId}-error` : undefined;
  const describedBy = [descriptionId, errorId].filter(Boolean).join(" ") || undefined;

  return (
    <Field className={className} data-invalid={error ? true : undefined}>
      <FieldLabel htmlFor={selectId}>{label}</FieldLabel>
      <Select
        items={options}
        value={value}
        onValueChange={(next) => {
          if (next != null) onChange(next);
        }}
      >
        <SelectTrigger
          aria-describedby={describedBy}
          aria-invalid={error ? true : undefined}
          className="w-full"
          disabled={disabled}
          id={selectId}
        >
          <SelectValue placeholder={placeholder} />
        </SelectTrigger>
        <SelectContent alignItemWithTrigger={false}>
          <SelectGroup>
            {options.map((option) => (
              <SelectItem key={option.value} value={option.value}>
                {option.label}
              </SelectItem>
            ))}
          </SelectGroup>
        </SelectContent>
      </Select>
      {description ? (
        <FieldDescription className="text-sm" id={descriptionId}>
          {description}
        </FieldDescription>
      ) : null}
      <FieldError id={errorId}>{error}</FieldError>
    </Field>
  );
}
