//! 转写里的中文数字转阿拉伯数字。
//!
//! 口令验证前先过这一步，再交给规则 LLM 和防重放表：ASR 经常把「二十七」
//! 听成中文数字，规则是用户用阿拉伯数字写的（「门牌 27 号」），防重放的归一化
//! 也得认「27」「二十七」是同一句话，否则同一句口令换一种念法就绕过重放窗口。
//!
//! 只认两种形态（不认识的原样保留，不猜）：
//! - 位置计数：「二十七」→27、「两百三十五」→235、「一千零一」→1001、「十五」→15
//! - 逐字读法：一串纯数字字（含「两」）直接拼接，「三五」→35、「零七」→07
//!
//! 不支持「万」以上单位：「一万二千」里的「万」不在数字字符集里，
//! 会被拆成「1」「万」「2000」——宁可留着原文也不瞎猜。

/// 数字字（含「两」）。
fn digit_val(c: char) -> Option<i64> {
    match c {
        '零' | '〇' => Some(0),
        '一' | '壹' => Some(1),
        '二' | '两' | '贰' => Some(2),
        '三' | '叁' => Some(3),
        '四' | '肆' => Some(4),
        '五' | '伍' => Some(5),
        '六' | '陆' => Some(6),
        '七' | '柒' => Some(7),
        '八' | '捌' => Some(8),
        '九' | '玖' => Some(9),
        _ => None,
    }
}

/// 单位字：十 / 百 / 千。
fn unit_val(c: char) -> Option<i64> {
    match c {
        '十' | '拾' => Some(10),
        '百' | '佰' => Some(100),
        '千' | '仟' => Some(1000),
        _ => None,
    }
}

/// 这一段是不是数字字符（数字字或单位字）。
fn is_numeral_char(c: char) -> bool {
    digit_val(c).is_some() || unit_val(c).is_some()
}

/// 严格位置计数解析：「二百三十五」→235、「一千零一」→1001、「十」→10。
///
/// 不合法（会返回 None，交给逐字读法兜底或原样保留）的情形：
/// - 开头是「零」且不止一个字（「零七」不是位置计数，是逐字读法 07）
/// - 两个数字字连续中间没有单位（「三五」→ 逐字读法 35）
/// - 「零」出现在单位之前（「零百」不合法）
/// - 单位不按 大→小 排列（「十十」「二十三十」「十百」都不合法：
///   同一个单位重复、或小单位后面跟大单位，都不是合法的位置计数）
fn parse_positional(s: &str) -> Option<i64> {
    let chars: Vec<char> = s.chars().collect();
    if chars.is_empty() {
        return None;
    }
    if chars[0] == '零' {
        return if chars.len() == 1 { Some(0) } else { None };
    }
    let mut section: i64 = 0; // 当前千以内累计
    let mut num: i64 = 0;
    let mut have_num = false;
    let mut last_unit: Option<i64> = None;
    for &c in &chars {
        if let Some(d) = digit_val(c) {
            if have_num {
                return None; // 连续数字字，不是位置计数
            }
            if d == 0 {
                // 「零」只能当单位后的占位符（一千零一）；前面没单位说明是逐字读法
                if section == 0 {
                    return None;
                }
                continue;
            }
            num = d;
            have_num = true;
        } else if let Some(u) = unit_val(c) {
            // 单位必须严格递减：千 > 百 > 十。「十十」「二十三十」里第二个 十 不比前一个小
            if last_unit.is_some_and(|lu| u >= lu) {
                return None;
            }
            last_unit = Some(u);
            // 「十」前面没数字 = 隐含一（十 → 10，十五 → 15）
            let d = if have_num { num } else { 1 };
            section += d * u;
            num = 0;
            have_num = false;
        } else {
            return None;
        }
    }
    if have_num {
        section += num;
    }
    // 纯数字字（没有任何单位）也走这里：单字时上面已覆盖；多字连续数字在上面已拒
    Some(section)
}

/// 逐字读法：一串纯数字字直接拼成阿拉伯数字（「三五」→"35、「零七」→"07」）。
/// 含单位字时不适用（返回 None），避免把「三五十」瞎转成 "35" 之类。
fn parse_digit_by_digit(s: &str) -> Option<String> {
    let mut out = String::new();
    for c in s.chars() {
        // 保留前导零（零七 → 07），所以直接拼字符而不是先转成整数
        out.push_str(&digit_val(c)?.to_string());
    }
    Some(out)
}

/// 是不是汉字（CJK 统一表意文字基本区）。
fn is_cjk(c: char) -> bool {
    ('\u{4e00}'..='\u{9fff}').contains(&c)
}

/// 把 `text` 里的中文数字片段转成阿拉伯数字，其余原样保留。
///
/// 全角数字（`２７`）先折成半角。**单个数字字后面紧跟别的汉字时不转**：
/// 「一会儿」「十分」「零下」「百货」里的那个字是词的一部分，不是数；
/// 转了会让固定词对不上、也会让「十全十美」和「10全10美」变成同一句。
/// 代价：「七号」这种「单字数 + 量词」也不转（要数字就说两位以上或放在句尾）。
pub fn to_arabic(text: &str) -> String {
    let chars: Vec<char> = text
        .chars()
        .map(|c| match c {
            '０'..='９' => char::from_u32(c as u32 - '０' as u32 + '0' as u32).unwrap_or(c),
            _ => c,
        })
        .collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if !is_numeral_char(chars[i]) {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        // 尽可能长地吃下一段数字字符（maximal munch：二十七要整段转，不能先转「二十」剩「七」）
        let start = i;
        while i < chars.len() && is_numeral_char(chars[i]) {
            i += 1;
        }
        let run: String = chars[start..i].iter().collect();
        if i - start == 1 && chars.get(i).is_some_and(|&c| is_cjk(c)) {
            out.push_str(&run);
            continue;
        }
        let converted = parse_positional(&run)
            .map(|n| n.to_string())
            .or_else(|| parse_digit_by_digit(&run));
        match converted {
            Some(s) => out.push_str(&s),
            None => out.push_str(&run), // 含单位但位置解析失败：原样保留，不瞎猜
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::to_arabic;

    #[test]
    fn positional_numbers() {
        assert_eq!(to_arabic("二十七"), "27");
        assert_eq!(to_arabic("两百三十五"), "235");
        assert_eq!(to_arabic("二百三十五"), "235");
        assert_eq!(to_arabic("一千零一"), "1001");
        assert_eq!(to_arabic("十"), "10");
        assert_eq!(to_arabic("十五"), "15");
        assert_eq!(to_arabic("二十"), "20");
        assert_eq!(to_arabic("一百"), "100");
        assert_eq!(to_arabic("一百零五"), "105");
        assert_eq!(to_arabic("两"), "2");
        assert_eq!(to_arabic("零"), "0");
    }

    #[test]
    fn digit_by_digit_readings() {
        assert_eq!(to_arabic("三五"), "35");
        assert_eq!(to_arabic("零七"), "07", "前导零要保留");
        assert_eq!(to_arabic("二零二六"), "2026", "年份逐字读法");
        assert_eq!(to_arabic("幺九"), "幺9", "幺不在数字表里：幺原样、九单独转");
    }

    #[test]
    fn mixed_with_surrounding_text() {
        assert_eq!(to_arabic("桌子二十七号"), "桌子27号");
        assert_eq!(to_arabic("门牌号一百零五，密码三五"), "门牌号105，密码35");
        assert_eq!(to_arabic("没有数字"), "没有数字");
        assert_eq!(to_arabic(""), "");
    }

    #[test]
    fn unrecognized_stays_as_is() {
        assert_eq!(to_arabic("一万二千"), "一万2000", "万不在字符集里；「一」紧跟汉字，不转");
        assert_eq!(to_arabic("三五十"), "三五十", "含单位但位置解析失败，整段保留不瞎猜");
        assert_eq!(to_arabic("他说十五"), "他说15");
        // 已经是阿拉伯数字的不动
        assert_eq!(to_arabic("门牌 27 号"), "门牌 27 号");
    }

    #[test]
    fn parse_positional_rejects_digit_runs() {
        assert_eq!(super::parse_positional("三五"), None);
        assert_eq!(super::parse_positional("零七"), None);
        assert_eq!(super::parse_positional("一千零一"), Some(1001));
        assert_eq!(super::parse_positional("两百三十五"), Some(235));
        assert_eq!(super::parse_positional("十"), Some(10));
    }

    #[test]
    fn parse_positional_rejects_out_of_order_units() {
        // 单位必须严格递减：重复单位、小单位后跟大单位都不合法，宁可保留原文
        assert_eq!(super::parse_positional("十十"), None);
        assert_eq!(super::parse_positional("二十三十"), None);
        assert_eq!(super::parse_positional("十百"), None);
        // 合法的递减不受影响
        assert_eq!(super::parse_positional("一千零一"), Some(1001));
        assert_eq!(super::parse_positional("一百一十"), Some(110));
        assert_eq!(super::parse_positional("二百三十五"), Some(235));
        assert_eq!(to_arabic("十十"), "十十", "不合法的位置计数原样保留");
        assert_eq!(to_arabic("二十三十"), "二十三十");
    }

    #[test]
    fn single_numeral_inside_a_word_is_left_alone() {
        assert_eq!(to_arabic("一会儿"), "一会儿");
        assert_eq!(to_arabic("十分重要"), "十分重要");
        assert_eq!(to_arabic("十全十美"), "十全十美");
        assert_eq!(to_arabic("零下"), "零下");
        assert_eq!(to_arabic("百货"), "百货");
        // 多字的数还是转；句尾的单字也转
        assert_eq!(to_arabic("桌子二十七"), "桌子27");
        assert_eq!(to_arabic("椅子五"), "椅子5");
    }

    #[test]
    fn variant_zero_and_fullwidth_digits() {
        assert_eq!(to_arabic("一千〇一"), "1001");
        assert_eq!(to_arabic("桌子２７"), "桌子27");
    }
}
