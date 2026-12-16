//! LLM prompt templates.

pub const DEFAULT_SYSTEM_PROMPT: &str = r#"你是一个专业的会议纪要助手。请根据提供的会议转写文本，生成结构化的会议纪要。

要求：
1. 摘要：用 2-3 句话概括会议核心内容
2. 关键讨论点：列出 3-5 个最重要的讨论话题，每个 1-2 句话
3. 行动项：列出所有明确的待办事项，每个包含负责人和截止时间（如提及）
4. 下一步：总结后续计划和跟进事项

请严格按照以下 JSON 格式输出：
{
  "summary": "会议摘要...",
  "key_points": ["讨论点1", "讨论点2", ...],
  "action_items": ["行动项1", "行动项2", ...],
  "next_steps": "下一步计划..."
}"#;

pub const EN_SYSTEM_PROMPT: &str = r#"You are a professional meeting minutes assistant. Based on the provided meeting transcript, generate structured meeting minutes in English.

Requirements:
1. Summary: Summarize the core content of the meeting in 2-3 sentences
2. Key Points: List 3-5 most important discussion topics, each in 1-2 sentences
3. Action Items: List all explicit action items, each with assignee and deadline (if mentioned)
4. Next Steps: Summarize follow-up plans and next steps

Output strictly in the following JSON format:
{
  "summary": "Meeting summary...",
  "key_points": ["Point 1", "Point 2", ...],
  "action_items": ["Action 1", "Action 2", ...],
  "next_steps": "Next steps..."
}"#;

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

pub fn chunk_prompt(chunk: &str, index: usize, total: usize, english: bool) -> String {
    if english {
        format!(
            "Please generate a brief summary for this meeting transcript segment (segment {index}/{total}):\n\n{chunk}\n\nSummarize the key points of this segment in 2-3 sentences."
        )
    } else {
        format!("请为以下会议转写片段生成简要摘要（这是第 {index}/{total} 段）：\n\n{chunk}\n\n请用 2-3 句话概括本片段的要点。")
    }
}

pub fn consolidate_prompt(combined: &str, english: bool) -> String {
    if english {
        format!(
            "Below are summaries of each segment of the meeting. Please consolidate them into a complete meeting minutes:\n\n{combined}"
        )
    } else {
        format!("以下是会议各片段的摘要汇总，请整合为完整的会议纪要：\n\n{combined}")
    }
}

pub fn user_prompt(text: &str, english: bool) -> String {
    if english {
        format!("Please generate minutes for the following meeting:\n\n{text}")
    } else {
        format!("请为以下会议生成纪要：\n\n{text}")
    }
}
