//! Reads a statement word by word, for what the parser does not know.

use crate::chunk::spell;
use sqlparser::tokenizer::Token;

/// Where the lines of a text start, so that the line of a place is found without
/// counting from the first one each time.
pub struct Lines(Vec<usize>);

impl Lines {
    pub fn new(text: &str) -> Lines {
        Lines(text.match_indices('\n').map(|(at, _)| at + 1).collect())
    }

    /// The first line is 1.
    pub fn of(&self, at: usize) -> u32 {
        self.0.partition_point(|start| *start <= at) as u32 + 1
    }
}

/// The words and signs of a statement, one after another.
#[derive(Clone)]
pub struct Words<'a> {
    pub left: &'a [Token],
}

pub fn is(token: &Token, word: &str) -> bool {
    matches!(token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word))
}

pub fn is_name(token: &Token, name: &str) -> bool {
    matches!(token, Token::Word(w) if w.value.eq_ignore_ascii_case(name))
}

impl<'a> Words<'a> {
    /// Takes these words if they come next.
    pub fn eat(&mut self, words: &str) -> bool {
        let mut rest = self.left;
        for word in words.split(' ') {
            match rest.split_first() {
                Some((first, after)) if is(first, word) => rest = after,
                _ => return false,
            }
        }
        self.left = rest;
        true
    }

    pub fn eat_any(&mut self, options: &[&str]) -> bool {
        options.iter().any(|o| self.eat(o))
    }

    pub fn eat_sign(&mut self, sign: &Token) -> bool {
        let found = self.left.first() == Some(sign);
        if found {
            self.left = &self.left[1..];
        }
        found
    }

    /// The last part of the name that comes next.
    pub fn name(&mut self) -> Option<String> {
        self.path().map(|(_, name)| name)
    }

    /// The name that comes next, and the schema in front of it.
    pub fn path(&mut self) -> Option<(Option<String>, String)> {
        let mut schema = None;
        let mut name: Option<String> = None;
        while let Some((Token::Word(w), rest)) = self.left.split_first() {
            schema = name.take();
            name = Some(w.value.to_lowercase());
            self.left = rest;
            if !self.eat_sign(&Token::Period) {
                break;
            }
        }
        name.map(|n| (schema, n))
    }

    /// What is inside the parentheses that come next.
    pub fn group(&mut self) -> Option<Words<'a>> {
        if self.left.first() != Some(&Token::LParen) {
            return None;
        }
        let mut depth = 0;
        for (i, t) in self.left.iter().enumerate() {
            match t {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                let inside = &self.left[1..i];
                self.left = &self.left[i + 1..];
                return Some(Words { left: inside });
            }
        }
        None
    }

    /// The parts between commas that are in no parentheses.
    pub fn parts(&self) -> Vec<Words<'a>> {
        let mut depth = 0;
        let split = self.left.split(|t| {
            match t {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                _ => {}
            }
            depth == 0 && *t == Token::Comma
        });
        split.map(|left| Words { left }).collect()
    }

    /// Where a word stands that is in no parentheses.
    pub fn position(&self, words: &[&str]) -> Option<usize> {
        let mut depth = 0;
        self.left.iter().position(|t| {
            match t {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                _ => {}
            }
            depth == 0 && words.iter().any(|w| is(t, w))
        })
    }

    pub fn has(&self, word: &str) -> bool {
        self.position(&[word]).is_some()
    }

    pub fn has_all(&self, words: &str) -> bool {
        (0..self.left.len()).any(|i| {
            let mut rest = Words {
                left: &self.left[i..],
            };
            rest.eat(words)
        })
    }

    /// Column names in a list, or nothing for an expression.
    pub fn columns(&self) -> Vec<String> {
        let parts = self.parts().into_iter();
        parts.filter_map(|mut p| p.name()).collect()
    }

    pub fn text(&self) -> String {
        let words: Vec<String> = self.left.iter().map(spell).collect();
        words.join(" ")
    }
}
