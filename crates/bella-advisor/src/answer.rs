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
    let mut found = None;
    let mut from = 0;
    while let Some(at) = text[from..].find('{').map(|at| from + at) {
        let mut values = serde_json::Deserializer::from_str(&text[at..]).into_iter::<Answer>();
        match values.next() {
            Some(Ok(answer)) => {
                found = Some(answer);
                from = at + values.byte_offset();
            }
            _ => from = at + 1,
        }
    }
    found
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
