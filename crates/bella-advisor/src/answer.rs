//! Reading a model's answer.

use bella_core::api::FailureClass;
use serde::Deserialize;

#[derive(Debug, Deserialize, PartialEq, Eq)]
pub(crate) struct Answer {
    #[serde(default)]
    pub lines: Vec<u64>,
    pub class: FailureClass,
    pub cause: String,
    #[serde(default)]
    pub others: u32,
}

/// The last JSON object in `text` that has the shape of an answer. Models
/// put prose, code fences or drafts around it.
pub(crate) fn parse(text: &str) -> Option<Answer> {
    let last_class = text.rfind("\"class\"")?;
    let mut end = last_class;
    // Scan right-to-left so the first valid Answer we decode is the last one
    // in `text`, avoiding O(N^2) reparsing of `{` characters in long prose.
    let mut attempts = 0usize;
    while let Some(at) = text[..end].rfind('{') {
        let mut values = serde_json::Deserializer::from_str(&text[at..]).into_iter::<Answer>();
        if let Some(Ok(answer)) = values.next() {
            return Some(answer);
        }
        attempts += 1;
        if attempts >= 256 {
            break;
        }
        end = at;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_answer_is_found_in_what_surrounds_it() {
        let last = "{\"lines\":[4],\"class\":\"compile\",\"cause\":\"b\",\"others\":1}";
        let text = format!(
            "<think>maybe {{\"lines\":[1],\"class\":\"test\",\"cause\":\"a\"}} or {{x}}</think>\n\
             ```json\n{last}\n```\nDone {{}}."
        );
        let answer = parse(&text).unwrap();
        assert_eq!((answer.lines, answer.others), (vec![4], 1));
        assert_eq!(answer.class, FailureClass::Compile);
        assert_eq!(
            parse("{\"class\":\"surprise\",\"cause\":\"é { x\"}").map(|a| a.class),
            Some(FailureClass::Other)
        );
        assert_eq!(parse("I cannot help with that. {"), None);
        assert_eq!(parse(""), None);
    }
}
