pub struct OutputFilter {
    start_str: String,
    stop_str: String,
    /// How many delimited sections to take, or `None` for every one the model emits.
    max_outputs: Option<usize>,
    enumerate_outputs: bool,
    buffer: String,
    inside_output: bool,
    outputs: Vec<String>,
}

impl OutputFilter {
    pub fn new(
        start_str: &str,
        stop_str: &str,
        max_outputs: Option<usize>,
        enumerate_outputs: bool,
    ) -> Self {
        Self {
            start_str: start_str.to_string(),
            stop_str: stop_str.to_string(),
            max_outputs,
            enumerate_outputs,
            buffer: String::new(),
            inside_output: false,
            outputs: Vec::new(),
        }
    }

    /// Whether every requested output has been captured and the current one closed.
    fn is_full(&self) -> bool {
        !self.inside_output
            && self
                .max_outputs
                .is_some_and(|max| self.outputs.len() >= max)
    }

    pub fn update(&mut self, chunk: &str) -> String {
        // Without delimiters the whole completion is the one output, and there is nothing to count.
        if self.start_str.is_empty() || self.stop_str.is_empty() {
            if self.outputs.is_empty() {
                self.outputs.push(String::new());
            }
            self.outputs.last_mut().unwrap().push_str(chunk);
            return chunk.to_string();
        }
        // Nothing past the requested number of outputs is kept, so nothing past it is shown either:
        // a model that emits a second `<answer>` when one was asked for should not have that second
        // one printed and then silently dropped from the result.
        if self.is_full() {
            return String::new();
        }

        self.buffer.push_str(chunk);
        let next_str = if self.inside_output {
            &self.stop_str
        } else {
            &self.start_str
        };
        let mut enumeration = String::new();
        if self.buffer.starts_with(next_str) && !next_str.is_empty() {
            self.buffer = self.buffer[next_str.len()..].to_string();
            self.inside_output = !self.inside_output;
            if self.inside_output {
                self.outputs.push(String::new());
                if self.enumerate_outputs {
                    if self.outputs.len() > 1 {
                        enumeration.push_str("\n\n");
                    }
                    enumeration.push_str(&format!("{}. ", self.outputs.len()));
                }
            }
        }

        let safe = safe_index(&self.buffer, next_str);

        let delta = if self.inside_output {
            self.buffer[..safe].to_string()
        } else {
            String::new()
        };
        self.buffer = self.buffer[safe..].to_string();
        if self.inside_output && !self.outputs.is_empty() {
            self.outputs.last_mut().unwrap().push_str(&delta);
        }
        format!("{enumeration}{delta}")
    }

    pub fn outputs(&self) -> Vec<String> {
        self.outputs.clone()
    }

    /// How many outputs are finished. The one currently streaming does not count until its
    /// `stop_str` arrives, and without delimiters the whole completion is one output that is only
    /// finished when the stream is — so this stays 0 there until the caller reports the total.
    pub fn completed(&self) -> usize {
        if self.start_str.is_empty() || self.stop_str.is_empty() || self.inside_output {
            return self.outputs.len().saturating_sub(1);
        }
        self.outputs.len()
    }
}

pub struct InvertedFilter {
    start_str: String,
    stop_str: String,
    buffer: String,
    passing_through: bool,
}

impl InvertedFilter {
    pub fn new(start_str: &str, stop_str: &str) -> Self {
        Self {
            start_str: start_str.to_string(),
            stop_str: stop_str.to_string(),
            buffer: String::new(),
            passing_through: true,
        }
    }

    pub fn update(&mut self, chunk: &str) -> String {
        self.buffer.push_str(chunk);
        let next_str = if self.passing_through {
            &self.start_str
        } else {
            &self.stop_str
        };

        if self.buffer.starts_with(next_str) && !next_str.is_empty() {
            self.buffer = self.buffer[next_str.len()..].to_string();
            self.passing_through = !self.passing_through;
        }

        let safe = safe_index(&self.buffer, next_str);
        let delta = if self.passing_through {
            self.buffer[..safe].to_string()
        } else {
            String::new()
        };
        self.buffer = self.buffer[safe..].to_string();
        delta
    }
}

fn safe_index(buffer: &str, next_str: &str) -> usize {
    if next_str.is_empty() {
        return buffer.len();
    }
    let mut safe = buffer.len();
    for (i, _) in buffer.char_indices() {
        if next_str.starts_with(&buffer[i..]) {
            safe = i;
            break;
        }
    }
    safe
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds a whole completion through the filter one character at a time — the worst case a
    /// stream can produce — and returns what was displayed.
    fn stream(filter: &mut OutputFilter, text: &str) -> String {
        text.chars()
            .map(|ch| filter.update(&ch.to_string()))
            .collect()
    }

    #[test]
    fn a_capped_filter_neither_keeps_nor_shows_a_surplus_output() {
        // The model was asked for one answer and gave two. The second is discarded, so it must not
        // have been printed on the way past — displaying `heyyou` for a result of `hey` is a lie.
        let mut filter = OutputFilter::new("<start>", "<end>", Some(1), false);
        let shown = stream(&mut filter, "<start>hey<end> <start>you<end>");
        assert_eq!(shown, "hey");
        assert_eq!(filter.outputs(), vec!["hey".to_string()]);
    }

    #[test]
    fn an_uncapped_filter_takes_every_output_the_model_emits() {
        let mut filter = OutputFilter::new("<start>", "<end>", None, true);
        let shown = stream(&mut filter, "<start>a<end> <start>b<end> <start>c<end>");
        assert_eq!(
            filter.outputs(),
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
        // Multi-output mode numbers them as they arrive.
        assert_eq!(shown, "1. a\n\n2. b\n\n3. c");
    }

    #[test]
    fn a_cap_stops_at_its_count_and_leaves_earlier_outputs_intact() {
        let mut filter = OutputFilter::new("<s>", "</s>", Some(2), false);
        stream(&mut filter, "<s>one</s><s>two</s><s>three</s>");
        assert_eq!(filter.outputs(), vec!["one".to_string(), "two".to_string()]);
    }

    #[test]
    fn completed_counts_only_outputs_whose_stop_str_arrived() {
        let mut filter = OutputFilter::new("<s>", "</s>", None, false);
        assert_eq!(filter.completed(), 0);
        stream(&mut filter, "<s>one");
        assert_eq!(filter.completed(), 0, "still streaming the first output");
        stream(&mut filter, "</s>");
        assert_eq!(filter.completed(), 1);
        stream(&mut filter, "<s>two</s>");
        assert_eq!(filter.completed(), 2);

        // Undelimited, the whole completion is one output that only ends when the stream does, so
        // nothing is counted here — the caller reports the total afterwards.
        let mut filter = OutputFilter::new("", "", Some(1), false);
        stream(&mut filter, "a reply");
        assert_eq!(filter.completed(), 0);
    }

    #[test]
    fn without_delimiters_the_whole_completion_is_the_output() {
        // The cap counts delimited sections; with no delimiters there is one output however long.
        let mut filter = OutputFilter::new("", "", Some(1), false);
        let shown = stream(&mut filter, "a whole reply");
        assert_eq!(shown, "a whole reply");
        assert_eq!(filter.outputs(), vec!["a whole reply".to_string()]);
    }
}
