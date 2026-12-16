//! LLM prompt templates.

/// How much detail the minutes contain (`llm_minutes_detail` setting).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailLevel {
    Concise,
    Standard,
    Detailed,
}

impl DetailLevel {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "concise" => Some(Self::Concise),
            "standard" => Some(Self::Standard),
            "detailed" => Some(Self::Detailed),
            _ => None,
        }
    }

    /// Setting value; missing / empty / unknown means `Detailed` (the default since v2.2).
    pub fn from_setting(value: Option<&str>) -> Self {
        value.and_then(Self::parse).unwrap_or(Self::Detailed)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Concise => "concise",
            Self::Standard => "standard",
            Self::Detailed => "detailed",
        }
    }
}

const ZH_RULES: &str = "通用规则：
- 只依据转写内容，不要编造；转写不清的地方注明「转写不清」，不要猜测人名和数字
- 没有对应内容的列表输出空数组 []";

const EN_RULES: &str = "General rules:
- Use only the transcript and never invent content; mark unclear passages as \"unclear in transcript\" instead of guessing names or numbers
- Output an empty array [] for lists with no content";

const ZH_BASIC_JSON: &str = r#"{
  "summary": "会议摘要...",
  "key_points": ["讨论点1", "讨论点2", ...],
  "action_items": ["行动项1", "行动项2", ...],
  "next_steps": "下一步计划..."
}"#;

const EN_BASIC_JSON: &str = r#"{
  "summary": "Meeting summary...",
  "key_points": ["Point 1", "Point 2", ...],
  "action_items": ["Action 1", "Action 2", ...],
  "next_steps": "Next steps..."
}"#;

const ZH_DETAILED_JSON: &str = r#"{
  "summary": "会议摘要...",
  "key_points": ["要点1", "要点2", ...],
  "decisions": ["决定1", ...],
  "action_items": ["行动项（负责人，截止时间）", ...],
  "key_figures": ["数字及其含义1", ...],
  "open_questions": ["待确认问题1", ...],
  "next_steps": "下一步计划...",
  "topics": [
    {"title": "议题名", "background": "背景与问题...", "discussion": "讨论经过、各方观点与方案...", "conclusion": "结论或当前状态..."}
  ]
}"#;

const EN_DETAILED_JSON: &str = r#"{
  "summary": "Meeting summary...",
  "key_points": ["Highlight 1", "Highlight 2", ...],
  "decisions": ["Decision 1", ...],
  "action_items": ["Action (owner, deadline)", ...],
  "key_figures": ["Figure and what it means", ...],
  "open_questions": ["Open question 1", ...],
  "next_steps": "Next steps...",
  "topics": [
    {"title": "Topic", "background": "Background and problem...", "discussion": "How it was discussed, viewpoints and proposals...", "conclusion": "Conclusion or current status..."}
  ]
}"#;

/// System prompt for the full minutes call.
pub fn system_prompt(level: DetailLevel, english: bool) -> String {
    let (requirements, format) = match (level, english) {
        (DetailLevel::Concise, false) => (
            "你是一个专业的会议纪要助手。请根据提供的会议转写文本，生成简洁的结构化会议纪要。

要求：
1. 摘要：用 1-2 句话概括会议核心内容
2. 关键讨论点：列出最多 3 个最重要的讨论话题，每个 1 句话
3. 行动项：列出所有明确的待办事项
4. 下一步：用 1 句话说明后续计划",
            ZH_BASIC_JSON,
        ),
        (DetailLevel::Standard, false) => (
            "你是一个专业的会议纪要助手。请根据提供的会议转写文本，生成结构化的会议纪要。

要求：
1. 摘要：用 2-3 句话概括会议核心内容
2. 关键讨论点：列出 3-5 个最重要的讨论话题，每个 1-2 句话
3. 行动项：列出所有明确的待办事项，每个包含负责人和截止时间（如提及）
4. 下一步：总结后续计划和跟进事项",
            ZH_BASIC_JSON,
        ),
        (DetailLevel::Detailed, false) => (
            "你是一个专业的会议纪要助手。请根据提供的会议转写文本，生成详细、完整的结构化会议纪要，让没有参会的人也能了解讨论经过和结论。

要求：
1. summary：一段 4-6 句话，说明会议目的、主要结论和整体进展
2. key_points：5-8 条一句话要点，作为速览
3. topics：逐一记录会上所有实质性议题（不设数量上限，相近的议题合并），每个议题包含 title（议题名）、background（背景与问题）、discussion（讨论经过、各方观点、提出的方案）、conclusion（结论或当前状态，没有结论时写明「未形成结论」）；每个字段 1-3 句，不要重复其他板块的内容
4. decisions：会上明确做出的决定
5. key_figures：会上提到的金额、比例、日期、版本号、指标等关键数据，每条写明数字及其含义
6. action_items：所有明确的待办事项，写明负责人和截止时间，未提及时注明「未明确」
7. open_questions：未达成结论或需要会后确认的问题
8. next_steps：一段话说明后续计划和跟进事项",
            ZH_DETAILED_JSON,
        ),
        (DetailLevel::Concise, true) => (
            "You are a professional meeting minutes assistant. Based on the provided meeting transcript, generate concise structured meeting minutes in English.

Requirements:
1. Summary: Summarize the core content of the meeting in 1-2 sentences
2. Key Points: List at most 3 of the most important discussion topics, one sentence each
3. Action Items: List all explicit action items
4. Next Steps: Describe the follow-up plan in one sentence",
            EN_BASIC_JSON,
        ),
        (DetailLevel::Standard, true) => (
            "You are a professional meeting minutes assistant. Based on the provided meeting transcript, generate structured meeting minutes in English.

Requirements:
1. Summary: Summarize the core content of the meeting in 2-3 sentences
2. Key Points: List 3-5 most important discussion topics, each in 1-2 sentences
3. Action Items: List all explicit action items, each with assignee and deadline (if mentioned)
4. Next Steps: Summarize follow-up plans and next steps",
            EN_BASIC_JSON,
        ),
        (DetailLevel::Detailed, true) => (
            "You are a professional meeting minutes assistant. Based on the provided meeting transcript, generate detailed, complete structured meeting minutes in English, so that someone who missed the meeting understands what was discussed and concluded.

Requirements:
1. summary: one paragraph of 4-6 sentences covering the purpose, main conclusions and overall progress
2. key_points: 5-8 one-line highlights as an at-a-glance overview
3. topics: record every substantive topic discussed (no limit on the number; merge closely related topics); each has title, background (context and problem), discussion (how it was discussed, viewpoints, proposals) and conclusion (the conclusion or current status; write \"no conclusion reached\" if there is none); keep each field to 1-3 sentences and do not repeat other sections
4. decisions: decisions explicitly made in the meeting
5. key_figures: amounts, ratios, dates, version numbers, metrics and other key data mentioned, each with its meaning
6. action_items: all explicit action items with owner and deadline; write \"not specified\" when not mentioned
7. open_questions: issues left unresolved or to be confirmed after the meeting
8. next_steps: one paragraph describing the follow-up plan",
            EN_DETAILED_JSON,
        ),
    };
    let (rules, output) = if english {
        (EN_RULES, "Output strictly in the following JSON format:")
    } else {
        (ZH_RULES, "请严格按照以下 JSON 格式输出：")
    };
    format!("{requirements}\n\n{rules}\n\n{output}\n{format}")
}

pub fn title_prompt(summary: &str, english: bool) -> String {
    if english {
        format!(
            "Based on the following meeting summary, generate a concise meeting title (8 words max). Return only the title, nothing else - no quotes, no punctuation, no explanation.\n\nMeeting summary: {summary}\n\nTitle:"
        )
    } else {
        format!(
            "请根据以下会议摘要，生成一个简洁的会议标题（10个字以内），只返回标题本身，不要包含任何额外说明、引号或标点。\n\n会议摘要：{summary}\n\n标题："
        )
    }
}

pub fn chunk_prompt(chunk: &str, index: usize, total: usize, level: DetailLevel, english: bool) -> String {
    match (level, english) {
        (DetailLevel::Detailed, true) => format!(
            "Please write detailed notes for this meeting transcript segment (segment {index}/{total}); they will be consolidated into full minutes later:\n\n{chunk}\n\nList what was discussed in this segment topic by topic (background, discussion, conclusion), then separately list the key figures, explicit decisions, action items and open questions that appear in it. About 300-500 words. Use only the transcript and do not invent anything."
        ),
        (DetailLevel::Detailed, false) => format!(
            "请为以下会议转写片段整理详细笔记（这是第 {index}/{total} 段），供后续汇总成完整纪要使用：\n\n{chunk}\n\n请按议题列出本段讨论的内容（背景、讨论经过、结论），并单独列出本段出现的关键数字、明确的决定、待办事项和未决问题。约 300-500 字，只依据原文，不要编造。"
        ),
        (_, true) => format!(
            "Please generate a brief summary for this meeting transcript segment (segment {index}/{total}):\n\n{chunk}\n\nSummarize the key points of this segment in 2-3 sentences."
        ),
        (_, false) => {
            format!("请为以下会议转写片段生成简要摘要（这是第 {index}/{total} 段）：\n\n{chunk}\n\n请用 2-3 句话概括本片段的要点。")
        }
    }
}

pub fn consolidate_prompt(combined: &str, level: DetailLevel, english: bool) -> String {
    match (level, english) {
        (DetailLevel::Detailed, true) => format!(
            "Below are detailed notes for each segment of the meeting. Please consolidate them into complete meeting minutes. Merge duplicate topics and keep every key figure, decision, action item and open question:\n\n{combined}"
        ),
        (DetailLevel::Detailed, false) => format!(
            "以下是会议各片段的详细笔记，请整合为一份完整的会议纪要。合并重复的议题，保留所有关键数字、决定、待办事项和未决问题：\n\n{combined}"
        ),
        (_, true) => format!(
            "Below are summaries of each segment of the meeting. Please consolidate them into a complete meeting minutes:\n\n{combined}"
        ),
        (_, false) => format!("以下是会议各片段的摘要汇总，请整合为完整的会议纪要：\n\n{combined}"),
    }
}

pub fn user_prompt(text: &str, english: bool) -> String {
    if english {
        format!("Please generate minutes for the following meeting:\n\n{text}")
    } else {
        format!("请为以下会议生成纪要：\n\n{text}")
    }
}
