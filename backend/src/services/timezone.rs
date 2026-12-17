//! 业务时区解析与本地日期/午夜换算。
//!
//! 优先读取系统 tzdata 的 TZif 文件；Windows 开发环境没有 zoneinfo 时
//! 回退到进程本地时区（`TZ` 环境变量或系统设置）。TZif 解析器自带最小
//! 构造测试，不依赖宿主机 tzdata 文件。

use chrono::{Duration as ChronoDuration, Local, NaiveDate, NaiveDateTime};

// --------------------------------------------------------------------- 时区

/// 业务时区在某一 UTC 时间戳的偏移（秒，东为正）。
///
/// 优先读取系统 tzdata（容器内已安装）；Windows 开发环境没有 zoneinfo，
/// 退回进程本地时区（`TZ` 环境变量或系统设置）。
fn timezone_offset(zone: &str, at: i64) -> i32 {
    let name = zone.trim();
    if name.is_empty() {
        return local_offset();
    }
    if name.eq_ignore_ascii_case("UTC")
        || name.eq_ignore_ascii_case("Etc/UTC")
        || name.eq_ignore_ascii_case("GMT")
        || name == "Z"
    {
        return 0;
    }
    if valid_zone_name(name) {
        for root in ["/usr/share/zoneinfo", "/usr/lib/zoneinfo", "/etc/zoneinfo"] {
            if let Ok(data) = std::fs::read(format!("{root}/{name}"))
                && let Some(offset) = parse_tzif(&data, at)
            {
                return offset;
            }
        }
        // 低频路径，接受每次请求重复告警；非法或缺失的 zone 影响统计口径，需可见。
        tracing::warn!(
            zone = name,
            "业务时区缺少 tzdata 文件，统计回退到容器本地时区"
        );
    }
    local_offset()
}

fn local_offset() -> i32 {
    Local::now().offset().local_minus_utc()
}

/// 只允许安全的相对路径，避免 `..` 穿越。
fn valid_zone_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('/')
        && !name.contains("..")
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '_' | '-' | '+' | '.'))
}

/// 当前业务日期。
pub(crate) fn local_date(zone: &str, now_utc: NaiveDateTime) -> NaiveDate {
    let offset = timezone_offset(zone, now_utc.and_utc().timestamp());
    (now_utc + ChronoDuration::seconds(offset as i64)).date()
}

/// 业务时区某一天零点对应的 UTC 时刻（naive UTC）。
pub(crate) fn local_midnight_utc(day: NaiveDate, zone: &str) -> NaiveDateTime {
    local_midnight_utc_with(day, |timestamp| timezone_offset(zone, timestamp))
}

/// 用给定的偏移函数计算某天零点对应的 UTC 时刻。
///
/// 两次询问偏移：先用 naive 零点作为猜测，再按第一次偏移修正后的时刻重取，
/// 保证 DST 切换日也能落到正确的本地零点。拆出偏移函数便于用纯逻辑测试。
fn local_midnight_utc_with(day: NaiveDate, offset_at: impl Fn(i64) -> i32) -> NaiveDateTime {
    let naive = day.and_hms_opt(0, 0, 0).expect("日期零点始终是合法时间");
    let guess = naive.and_utc().timestamp();
    let first = offset_at(guess);
    let offset = offset_at(guess - first as i64);
    naive - ChronoDuration::seconds(offset as i64)
}

/// 读取 TZif 文件，返回指定时刻适用的 UTC 偏移（秒）。
fn parse_tzif(data: &[u8], at: i64) -> Option<i32> {
    fn read_header(data: &[u8], position: usize) -> Option<(u8, [usize; 6], usize)> {
        if position + 44 > data.len() || &data[position..position + 4] != b"TZif" {
            return None;
        }
        let version = data[position + 4];
        let mut counts = [0usize; 6];
        for (index, slot) in counts.iter_mut().enumerate() {
            let start = position + 20 + index * 4;
            *slot = u32::from_be_bytes(data[start..start + 4].try_into().ok()?) as usize;
        }
        Some((version, counts, position + 44))
    }

    fn block_size(counts: [usize; 6], time_size: usize) -> Option<usize> {
        let [isut, isstd, leap, timecnt, typecnt, charcnt] = counts;
        let mut total = 0usize;
        total = total.checked_add(timecnt.checked_mul(time_size)?)?;
        total = total.checked_add(timecnt)?;
        total = total.checked_add(typecnt.checked_mul(6)?)?;
        total = total.checked_add(charcnt)?;
        total = total.checked_add(leap.checked_mul(time_size + 4)?)?;
        total = total.checked_add(isstd)?;
        total = total.checked_add(isut)?;
        Some(total)
    }

    let (version, counts, start) = read_header(data, 0)?;
    let (counts, start, time_size) = if version >= b'2' {
        let next = start + block_size(counts, 4)?;
        let (_, counts, start) = read_header(data, next)?;
        (counts, start, 8usize)
    } else {
        (counts, start, 4usize)
    };

    let [_, _, _, timecnt, typecnt, _] = counts;
    if typecnt == 0 {
        return None;
    }
    let transitions_end = start.checked_add(timecnt.checked_mul(time_size)?)?;
    let indices_start = transitions_end;
    let info_start = indices_start.checked_add(timecnt)?;
    if info_start.checked_add(typecnt.checked_mul(6)?)? > data.len() {
        return None;
    }

    let read_time = |index: usize| -> Option<i64> {
        let position = start + index * time_size;
        if time_size == 4 {
            Some(i32::from_be_bytes(data[position..position + 4].try_into().ok()?) as i64)
        } else {
            Some(i64::from_be_bytes(
                data[position..position + 8].try_into().ok()?,
            ))
        }
    };

    let type_index = if timecnt == 0 {
        // 没有转换记录时使用第一个标准时间类型（规范建议）。
        (0..typecnt)
            .find(|&index| data[info_start + index * 6 + 4] == 0)
            .unwrap_or(0)
    } else if at < read_time(0)? {
        (0..typecnt)
            .find(|&index| data[info_start + index * 6 + 4] == 0)
            .unwrap_or(0)
    } else {
        // 找到最后一个 <= at 的转换。
        let mut low = 0usize;
        let mut high = timecnt;
        while low < high {
            let middle = (low + high) / 2;
            if read_time(middle)? <= at {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        let index = data[indices_start + low - 1] as usize;
        if index < typecnt { index } else { 0 }
    };

    let position = info_start + type_index * 6;
    Some(i32::from_be_bytes(
        data[position..position + 4].try_into().ok()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- 最小 TZif 构造：测试不读取系统 tzdata，避免依赖宿主机时区文件。 ----

    fn tzif_header(out: &mut Vec<u8>, version: u8, timecnt: usize, typecnt: usize, charcnt: usize) {
        out.extend_from_slice(b"TZif");
        out.push(version);
        out.extend_from_slice(&[0u8; 15]);
        // 顺序：isutcnt, isstdcnt, leapcnt, timecnt, typecnt, charcnt。
        for count in [0u32, 0, 0, timecnt as u32, typecnt as u32, charcnt as u32] {
            out.extend_from_slice(&count.to_be_bytes());
        }
    }

    fn tzif_block(
        out: &mut Vec<u8>,
        time_size: usize,
        transitions: &[i64],
        indices: &[u8],
        types: &[(i32, bool)],
        designations: &[u8],
    ) {
        for &timestamp in transitions {
            if time_size == 4 {
                out.extend_from_slice(&(timestamp as i32).to_be_bytes());
            } else {
                out.extend_from_slice(&timestamp.to_be_bytes());
            }
        }
        out.extend_from_slice(indices);
        for &(offset, is_dst) in types {
            out.extend_from_slice(&offset.to_be_bytes());
            out.push(u8::from(is_dst));
            out.push(0);
        }
        out.extend_from_slice(designations);
    }

    fn build_tzif(
        version: u8,
        transitions: &[i64],
        indices: &[u8],
        types: &[(i32, bool)],
        designations: &[u8],
    ) -> Vec<u8> {
        assert_eq!(transitions.len(), indices.len());
        let mut out = Vec::new();
        if version >= b'2' {
            // v2 文件的首个头部也标记为 '2'，但第一块（v1 兼容块）计数为零，
            // 解析器据此跳到第二个头部再按 64 位时间解析。
            tzif_header(&mut out, version, 0, 0, 0);
        }
        let time_size = if version >= b'2' { 8 } else { 4 };
        tzif_header(
            &mut out,
            version,
            transitions.len(),
            types.len(),
            designations.len(),
        );
        tzif_block(
            &mut out,
            time_size,
            transitions,
            indices,
            types,
            designations,
        );
        out
    }

    #[test]
    fn parse_tzif_supports_v1_and_v2_fixed_offsets() {
        let types = [(28_800, false)]; // Asia/Shanghai +08:00
        for version in [0u8, b'2'] {
            let data = build_tzif(version, &[], &[], &types, b"UTC\0");
            assert_eq!(parse_tzif(&data, 1_700_000_000), Some(28_800), "v{version}");
        }
        // Asia/Kathmandu +05:45（非整点偏移）
        let data = build_tzif(b'2', &[], &[], &[(20_700, false)], b"NPT\0");
        assert_eq!(parse_tzif(&data, 0), Some(20_700));
    }

    #[test]
    fn parse_tzif_applies_dst_transitions() {
        // America/New_York：EST(-05:00) → EDT(-04:00) → EST(-05:00)。
        let transitions = [1_710_054_000, 1_730_613_600];
        let indices = [1u8, 0];
        let types = [(-18_000, false), (-14_400, true)];
        for version in [0u8, b'2'] {
            let data = build_tzif(version, &transitions, &indices, &types, b"EST\0EDT\0");
            // 首个转换之前回退到标准时间类型。
            assert_eq!(parse_tzif(&data, 0), Some(-18_000));
            assert_eq!(
                parse_tzif(&data, transitions[0] - 1),
                Some(-18_000),
                "DST 开始前"
            );
            assert_eq!(parse_tzif(&data, transitions[0]), Some(-14_400), "DST 开始");
            assert_eq!(
                parse_tzif(&data, transitions[1] - 1),
                Some(-14_400),
                "DST 结束前"
            );
            assert_eq!(parse_tzif(&data, transitions[1]), Some(-18_000), "DST 结束");
        }
    }

    #[test]
    fn parse_tzif_rejects_malformed_input() {
        assert_eq!(parse_tzif(b"", 0), None);
        assert_eq!(parse_tzif(b"TZif", 0), None);

        // typecnt 为 0 时没有可用的时间类型。
        let mut no_types = Vec::new();
        tzif_header(&mut no_types, b'\0', 0, 0, 0);
        assert_eq!(parse_tzif(&no_types, 0), None);

        // 头部声明的转换记录与类型记录超出实际数据。
        let mut truncated = Vec::new();
        tzif_header(&mut truncated, b'\0', 1, 1, 1);
        assert_eq!(parse_tzif(&truncated, 0), None);
    }

    #[test]
    fn timezone_offset_handles_utc_aliases_unknown_and_unsafe_zones() {
        for zone in ["UTC", "utc", "Etc/UTC", "GMT", "Z"] {
            assert_eq!(timezone_offset(zone, 1_700_000_000), 0, "{zone}");
        }
        // 空值、未知 zone 与含路径穿越的非法 zone 都回退到进程本地偏移。
        let local = local_offset();
        for zone in ["", "Not/AZone", "Asia/../UTC", "/etc/passwd"] {
            assert_eq!(timezone_offset(zone, 1_700_000_000), local, "{zone}");
        }
        assert!(valid_zone_name("Asia/Shanghai"));
        assert!(!valid_zone_name("../etc/passwd"));
        assert!(!valid_zone_name("/etc/passwd"));
    }

    #[test]
    fn local_midnight_utc_applies_offsets_and_dst() {
        let date = NaiveDate::from_ymd_opt(2024, 3, 10).unwrap();
        let at = |day: NaiveDate, hour: u32, minute: u32| day.and_hms_opt(hour, minute, 0).unwrap();

        // UTC 时区：零点就是零点。
        assert_eq!(local_midnight_utc(date, "UTC"), at(date, 0, 0));
        assert_eq!(local_midnight_utc_with(date, |_| 0), at(date, 0, 0));

        // Asia/Shanghai +08:00 → 前一天 16:00 UTC。
        assert_eq!(
            local_midnight_utc_with(date, |_| 28_800),
            at(NaiveDate::from_ymd_opt(2024, 3, 9).unwrap(), 16, 0)
        );
        // Asia/Kathmandu +05:45 → 前一天 18:15 UTC。
        assert_eq!(
            local_midnight_utc_with(date, |_| 20_700),
            at(NaiveDate::from_ymd_opt(2024, 3, 9).unwrap(), 18, 15)
        );

        // America/New_York：3-10 本地零点仍是 EST(-05:00)，3-11 已是 EDT(-04:00)。
        let ny_offset = |timestamp: i64| {
            if (1_710_054_000..1_730_613_600).contains(&timestamp) {
                -14_400
            } else {
                -18_000
            }
        };
        assert_eq!(local_midnight_utc_with(date, ny_offset), at(date, 5, 0));
        let after = NaiveDate::from_ymd_opt(2024, 3, 11).unwrap();
        assert_eq!(local_midnight_utc_with(after, ny_offset), at(after, 4, 0));
    }
}
