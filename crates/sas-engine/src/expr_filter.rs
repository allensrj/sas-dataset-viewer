use crate::column::{ColumnData, ColumnarTable, StringColumn, MISSING_SYSTEM, MISSING_VALID};
use crate::sas_format::{format_numeric_value, parse_numeric_or_date_input};
use crate::types::{SasDateKind, VariableMeta};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Parsed SAS-style filter expression (e.g. `VISIT?"计划外" and lborres EQ "10"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FilterExpr {
    pub raw: String,
    pub root: ExprNode,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ExprNode {
    And(Box<ExprNode>, Box<ExprNode>),
    Or(Box<ExprNode>, Box<ExprNode>),
    Not(Box<ExprNode>),
    Cmp {
        col: String,
        op: CmpOp,
        rhs: LiteralOrCol,
    },
    Contains {
        col: String,
        needle: String,
        negated: bool,
    },
    Like {
        col: String,
        pattern: String,
        negated: bool,
    },
    InList {
        col: String,
        items: Vec<Literal>,
        negated: bool,
    },
    Between {
        col: String,
        low: Literal,
        high: Literal,
        negated: bool,
    },
    IsMissing {
        col: String,
        negated: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CmpOp {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Literal {
    Str(String),
    Num(f64),
    DateLit(String),
    DateTimeLit(String),
    TimeLit(String),
    /// `None` = system missing (`.`), `Some(b'A'..=b'Z' | b'_')` = tagged missing (`.A`..`.Z`, `._`).
    Missing(Option<u8>),
    /// Bare unquoted identifier on RHS (resolved as column comparison if column exists, else string).
    Ident(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LiteralOrCol {
    Lit(Literal),
}

// ===== Lexer =====

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Ident(String),
    Str(String),
    DateLit(String),
    DateTimeLit(String),
    TimeLit(String),
    Num(f64),
    Missing(Option<u8>),
    LParen,
    RParen,
    Comma,
    Semicolon,
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
    Question,
    NotQuestion,
    AndSym,
    OrSym,
    NotSym,
}

fn is_double_quote(ch: char) -> bool {
    matches!(ch, '"' | '“' | '”')
}

fn is_single_quote(ch: char) -> bool {
    matches!(ch, '\'' | '‘' | '’')
}

fn is_ident_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_'
}

fn is_ident_continue(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn tokenize(input: &str) -> Result<Vec<Token>, String> {
    let chars: Vec<char> = input.chars().collect();
    let len = chars.len();
    let mut i = 0;
    let mut tokens = Vec::new();

    while i < len {
        let ch = chars[i];
        if ch.is_whitespace() || ch == '\u{3000}' {
            i += 1;
            continue;
        }

        // Quoted string (supports ASCII & Chinese curly quotes, SAS doubled-quote escaping, and '01JAN2025'd suffixes)
        if is_double_quote(ch) || is_single_quote(ch) {
            let is_dq = is_double_quote(ch);
            i += 1;
            let mut s = String::new();
            let mut closed = false;
            while i < len {
                let c = chars[i];
                let matches_delim = if is_dq {
                    is_double_quote(c)
                } else {
                    is_single_quote(c)
                };
                if matches_delim {
                    // SAS doubled quote escape ("" or '')
                    if i + 1 < len {
                        let next_c = chars[i + 1];
                        let next_matches = if is_dq {
                            is_double_quote(next_c)
                        } else {
                            is_single_quote(next_c)
                        };
                        if next_matches && c == next_c {
                            s.push(if is_dq { '"' } else { '\'' });
                            i += 2;
                            continue;
                        }
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                s.push(c);
                i += 1;
            }
            if !closed {
                return Err("引号未闭合".to_string());
            }

            // Optional SAS temporal literal suffix: '01JAN2025'd / '01JAN2025:00:00:00'dt / '12:00:00't
            if i < len && chars[i].is_ascii_alphabetic() {
                let suf_start = i;
                while i < len && is_ident_continue(chars[i]) {
                    i += 1;
                }
                let suf: String = chars[suf_start..i].iter().collect();
                match suf.to_ascii_lowercase().as_str() {
                    "d" => tokens.push(Token::DateLit(s)),
                    "dt" => tokens.push(Token::DateTimeLit(s)),
                    "t" => tokens.push(Token::TimeLit(s)),
                    _ => {
                        // Not a temporal suffix: rewind so it parses normally (e.g. `VISIT?"计划外"and ...`)
                        i = suf_start;
                        tokens.push(Token::Str(s));
                    }
                }
            } else {
                tokens.push(Token::Str(s));
            }
            continue;
        }

        // Normalize fullwidth ASCII punctuation outside quotes
        let norm = match ch {
            '（' => '(',
            '）' => ')',
            '，' => ',',
            '；' => ';',
            '？' => '?',
            '＝' => '=',
            '＜' => '<',
            '＞' => '>',
            '！' => '!',
            other => other,
        };

        match norm {
            '(' => {
                tokens.push(Token::LParen);
                i += 1;
            }
            ')' => {
                tokens.push(Token::RParen);
                i += 1;
            }
            ',' => {
                tokens.push(Token::Comma);
                i += 1;
            }
            ';' => {
                tokens.push(Token::Semicolon);
                i += 1;
            }
            '?' => {
                tokens.push(Token::Question);
                i += 1;
            }
            '=' => {
                if i + 1 < len && matches!(chars[i + 1], '=' | '＝') {
                    i += 2;
                } else {
                    i += 1;
                }
                tokens.push(Token::Eq);
            }
            '!' | '^' | '~' => {
                let next = chars.get(i + 1).copied();
                match next {
                    Some('=' | '＝') => {
                        tokens.push(Token::Ne);
                        i += 2;
                    }
                    Some('?' | '？') => {
                        tokens.push(Token::NotQuestion);
                        i += 2;
                    }
                    _ => {
                        tokens.push(Token::NotSym);
                        i += 1;
                    }
                }
            }
            '<' => {
                let next = chars.get(i + 1).copied();
                match next {
                    Some('=' | '＝') => {
                        tokens.push(Token::Le);
                        i += 2;
                    }
                    Some('>' | '＞') => {
                        tokens.push(Token::Ne);
                        i += 2;
                    }
                    _ => {
                        tokens.push(Token::Lt);
                        i += 1;
                    }
                }
            }
            '>' => {
                if matches!(chars.get(i + 1).copied(), Some('=' | '＝')) {
                    tokens.push(Token::Ge);
                    i += 2;
                } else {
                    tokens.push(Token::Gt);
                    i += 1;
                }
            }
            '&' => {
                if chars.get(i + 1) == Some(&'&') {
                    i += 2;
                } else {
                    i += 1;
                }
                tokens.push(Token::AndSym);
            }
            '|' => {
                if chars.get(i + 1) == Some(&'|') {
                    i += 2;
                } else {
                    i += 1;
                }
                tokens.push(Token::OrSym);
            }
            '.' => {
                // Decimal number `.5` vs SAS missing `.` / `.A`..`.Z` / `._`
                if chars.get(i + 1).is_some_and(|c| c.is_ascii_digit()) {
                    let num = lex_number(&chars, &mut i)?;
                    tokens.push(Token::Num(num));
                } else if let Some(&tag_ch) = chars.get(i + 1) {
                    if (tag_ch.is_ascii_alphabetic() || tag_ch == '_')
                        && !chars.get(i + 2).is_some_and(|c| is_ident_continue(*c))
                    {
                        let tag = if tag_ch == '_' {
                            b'_'
                        } else {
                            tag_ch.to_ascii_uppercase() as u8
                        };
                        tokens.push(Token::Missing(Some(tag)));
                        i += 2;
                    } else {
                        tokens.push(Token::Missing(None));
                        i += 1;
                    }
                } else {
                    tokens.push(Token::Missing(None));
                    i += 1;
                }
            }
            c if c.is_ascii_digit()
                || ((c == '-' || c == '+')
                    && chars
                        .get(i + 1)
                        .is_some_and(|n| n.is_ascii_digit() || *n == '.')) =>
            {
                let num = lex_number(&chars, &mut i)?;
                tokens.push(Token::Num(num));
            }
            c if is_ident_start(c) => {
                let start = i;
                while i < len && is_ident_continue(chars[i]) {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                tokens.push(Token::Ident(word));
            }
            other => {
                return Err(format!("无法识别的字符: '{other}'"));
            }
        }
    }

    Ok(tokens)
}

fn lex_number(chars: &[char], i: &mut usize) -> Result<f64, String> {
    let start = *i;
    if matches!(chars.get(*i), Some('+' | '-')) {
        *i += 1;
    }
    let mut has_digit = false;
    while *i < chars.len() && chars[*i].is_ascii_digit() {
        has_digit = true;
        *i += 1;
    }
    if chars.get(*i) == Some(&'.') {
        *i += 1;
        while *i < chars.len() && chars[*i].is_ascii_digit() {
            has_digit = true;
            *i += 1;
        }
    }
    if has_digit && matches!(chars.get(*i), Some('e' | 'E')) {
        let exp_pos = *i;
        *i += 1;
        if matches!(chars.get(*i), Some('+' | '-')) {
            *i += 1;
        }
        let mut exp_digits = false;
        while *i < chars.len() && chars[*i].is_ascii_digit() {
            exp_digits = true;
            *i += 1;
        }
        if !exp_digits {
            *i = exp_pos;
        }
    }
    let raw: String = chars[start..*i].iter().collect();
    raw.parse::<f64>()
        .map_err(|_| format!("无效数值: {raw}"))
}

// ===== Recursive Descent Parser =====

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn new(tokens: Vec<Token>) -> Self {
        Self { tokens, pos: 0 }
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn peek_n(&self, offset: usize) -> Option<&Token> {
        self.tokens.get(self.pos + offset)
    }

    fn next(&mut self) -> Option<Token> {
        if self.pos < self.tokens.len() {
            let tok = self.tokens[self.pos].clone();
            self.pos += 1;
            Some(tok)
        } else {
            None
        }
    }

    fn peek_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Some(Token::Ident(w)) if w.eq_ignore_ascii_case(kw))
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.peek_kw(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn parse_root(&mut self) -> Result<ExprNode, String> {
        // Allow optional SAS `where ...;` wrapper when `where` is not itself used as a column name
        if self.peek_kw("where") && !self.next_is_predicate_op() {
            self.pos += 1;
        }
        let expr = self.parse_or()?;
        while matches!(self.peek(), Some(Token::Semicolon)) {
            self.pos += 1;
        }
        if let Some(rem) = self.peek() {
            return Err(format!("表达式尾部存在多余内容: {}", describe_token(rem)));
        }
        Ok(expr)
    }

    fn next_is_predicate_op(&self) -> bool {
        match self.peek_n(1) {
            Some(
                Token::Eq
                | Token::Ne
                | Token::Gt
                | Token::Ge
                | Token::Lt
                | Token::Le
                | Token::Question
                | Token::NotQuestion,
            ) => true,
            Some(Token::Ident(w)) => matches!(
                w.to_ascii_lowercase().as_str(),
                "eq" | "ne"
                    | "gt"
                    | "ge"
                    | "lt"
                    | "le"
                    | "in"
                    | "contains"
                    | "like"
                    | "between"
                    | "is"
                    | "not"
            ),
            _ => false,
        }
    }

    fn parse_or(&mut self) -> Result<ExprNode, String> {
        let mut lhs = self.parse_and()?;
        while matches!(self.peek(), Some(Token::OrSym)) || self.peek_kw("or") {
            self.pos += 1;
            let rhs = self.parse_and()?;
            lhs = ExprNode::Or(Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_and(&mut self) -> Result<ExprNode, String> {
        let mut lhs = self.parse_not()?;
        while matches!(self.peek(), Some(Token::AndSym)) || self.peek_kw("and") {
            self.pos += 1;
            let rhs = self.parse_not()?;
            lhs = ExprNode::And(Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_not(&mut self) -> Result<ExprNode, String> {
        if matches!(self.peek(), Some(Token::NotSym)) || self.peek_kw("not") {
            self.pos += 1;
            let inner = self.parse_not()?;
            return Ok(ExprNode::Not(Box::new(inner)));
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Result<ExprNode, String> {
        if matches!(self.peek(), Some(Token::LParen)) {
            self.pos += 1;
            let inner = self.parse_or()?;
            if !matches!(self.next(), Some(Token::RParen)) {
                return Err("缺少右括号 ')'".to_string());
            }
            return Ok(inner);
        }

        let col = match self.next() {
            Some(Token::Ident(name)) => name,
            Some(tok) => return Err(format!("期望变量名，但遇到 {}", describe_token(&tok))),
            None => return Err("表达式不完整，缺少条件".to_string()),
        };

        // Check `IS [NOT] MISSING / NULL`
        if self.eat_kw("is") {
            let negated = self.eat_kw("not");
            if self.eat_kw("missing") || self.eat_kw("null") {
                return Ok(ExprNode::IsMissing { col, negated });
            }
            return Err(format!("'{col} IS' 后应为 MISSING 或 NULL"));
        }

        // Check negated suffix operators: `col NOT IN (...)`, `col NOT CONTAINS "..."`, `col NOT ? "..."`, `col NOT LIKE "..."`, `col NOT BETWEEN a AND b`
        let prefix_not = self.eat_kw("not") || matches!(self.peek(), Some(Token::NotSym));
        if prefix_not && matches!(self.peek(), Some(Token::NotSym)) {
            self.pos += 1;
        }

        if self.eat_kw("in") {
            return self.parse_in_list(col, prefix_not);
        }
        if self.eat_kw("contains") || matches!(self.peek(), Some(Token::Question)) {
            if matches!(self.peek(), Some(Token::Question)) {
                self.pos += 1;
            }
            let needle = self.parse_string_or_scalar_text("CONTAINS / ?")?;
            return Ok(ExprNode::Contains {
                col,
                needle,
                negated: prefix_not,
            });
        }
        if !prefix_not && matches!(self.peek(), Some(Token::NotQuestion)) {
            self.pos += 1;
            let needle = self.parse_string_or_scalar_text("!? / ^?")?;
            return Ok(ExprNode::Contains {
                col,
                needle,
                negated: true,
            });
        }
        if self.eat_kw("like") {
            let pattern = self.parse_string_or_scalar_text("LIKE")?;
            return Ok(ExprNode::Like {
                col,
                pattern,
                negated: prefix_not,
            });
        }
        if self.eat_kw("between") {
            let low = self.parse_literal()?;
            if !self.eat_kw("and") {
                return Err(format!("'{col} BETWEEN' 缺少 AND 关键字"));
            }
            let high = self.parse_literal()?;
            return Ok(ExprNode::Between {
                col,
                low,
                high,
                negated: prefix_not,
            });
        }

        if prefix_not {
            return Err(format!(
                "'{col} NOT' 后应为 IN / CONTAINS / ? / LIKE / BETWEEN"
            ));
        }

        // Comparison operators: = / EQ, != / NE / ^=, > / GT, >= / GE, < / LT, <= / LE
        let op = match self.next() {
            Some(Token::Eq) => CmpOp::Eq,
            Some(Token::Ne) => CmpOp::Ne,
            Some(Token::Gt) => CmpOp::Gt,
            Some(Token::Ge) => CmpOp::Ge,
            Some(Token::Lt) => CmpOp::Lt,
            Some(Token::Le) => CmpOp::Le,
            Some(Token::Ident(w)) => match w.to_ascii_lowercase().as_str() {
                "eq" => CmpOp::Eq,
                "ne" => CmpOp::Ne,
                "gt" => CmpOp::Gt,
                "ge" => CmpOp::Ge,
                "lt" => CmpOp::Lt,
                "le" => CmpOp::Le,
                _ => {
                    return Err(format!(
                        "变量 '{col}' 后缺少有效运算符（如 =, EQ, !=, >, >=, <, <=, ?, CONTAINS, IN, BETWEEN, IS MISSING），遇到 '{w}'"
                    ));
                }
            },
            Some(tok) => {
                return Err(format!(
                    "变量 '{col}' 后缺少有效运算符，遇到 {}",
                    describe_token(&tok)
                ));
            }
            None => {
                return Err(format!(
                    "变量 '{col}' 后缺少运算符与比较值（例如: {col} = \"值\" 或 {col} ? \"关键词\"）"
                ));
            }
        };

        let lit = self.parse_literal()?;
        Ok(ExprNode::Cmp {
            col,
            op,
            rhs: LiteralOrCol::Lit(lit),
        })
    }

    fn parse_in_list(&mut self, col: String, negated: bool) -> Result<ExprNode, String> {
        if !matches!(self.next(), Some(Token::LParen)) {
            return Err(format!("'{col} IN' 后需要括号列表，例如: {col} IN (\"A\", \"B\")"));
        }
        let mut items = Vec::new();
        while !matches!(self.peek(), Some(Token::RParen) | None) {
            items.push(self.parse_literal()?);
            // SAS allows comma OR whitespace separation inside IN (...)
            if matches!(self.peek(), Some(Token::Comma)) {
                self.pos += 1;
            }
        }
        if !matches!(self.next(), Some(Token::RParen)) {
            return Err(format!("'{col} IN (...)' 缺少右括号 ')'"));
        }
        if items.is_empty() {
            return Err(format!("'{col} IN ()' 列表不能为空"));
        }
        Ok(ExprNode::InList {
            col,
            items,
            negated,
        })
    }

    fn parse_string_or_scalar_text(&mut self, op_name: &str) -> Result<String, String> {
        match self.next() {
            Some(Token::Str(s))
            | Some(Token::DateLit(s))
            | Some(Token::DateTimeLit(s))
            | Some(Token::TimeLit(s))
            | Some(Token::Ident(s)) => Ok(s),
            Some(Token::Num(v)) => Ok(crate::sas_format::format_plain_number(v, None)),
            Some(tok) => Err(format!(
                "{op_name} 右侧需要字符串，遇到 {}",
                describe_token(&tok)
            )),
            None => Err(format!("{op_name} 右侧缺少匹配文本")),
        }
    }

    fn parse_literal(&mut self) -> Result<Literal, String> {
        match self.next() {
            Some(Token::Str(s)) => Ok(Literal::Str(s)),
            Some(Token::Num(v)) => Ok(Literal::Num(v)),
            Some(Token::DateLit(s)) => Ok(Literal::DateLit(s)),
            Some(Token::DateTimeLit(s)) => Ok(Literal::DateTimeLit(s)),
            Some(Token::TimeLit(s)) => Ok(Literal::TimeLit(s)),
            Some(Token::Missing(tag)) => Ok(Literal::Missing(tag)),
            Some(Token::Ident(w)) => Ok(Literal::Ident(w)),
            Some(tok) => Err(format!("期望比较值，遇到 {}", describe_token(&tok))),
            None => Err("缺少比较值".to_string()),
        }
    }
}

fn describe_token(tok: &Token) -> String {
    match tok {
        Token::Ident(s) => format!("'{s}'"),
        Token::Str(s) => format!("\"{s}\""),
        Token::DateLit(s) => format!("'{s}'d"),
        Token::DateTimeLit(s) => format!("'{s}'dt"),
        Token::TimeLit(s) => format!("'{s}'t"),
        Token::Num(v) => format!("{v}"),
        Token::Missing(None) => ".".to_string(),
        Token::Missing(Some(t)) => format!(".{}", *t as char),
        Token::LParen => "'('".to_string(),
        Token::RParen => "')'".to_string(),
        Token::Comma => "','".to_string(),
        Token::Semicolon => "';'".to_string(),
        Token::Eq => "'='".to_string(),
        Token::Ne => "'!='".to_string(),
        Token::Gt => "'>'".to_string(),
        Token::Ge => "'>='".to_string(),
        Token::Lt => "'<'".to_string(),
        Token::Le => "'<='".to_string(),
        Token::Question => "'?'".to_string(),
        Token::NotQuestion => "'!?'".to_string(),
        Token::AndSym => "'&'".to_string(),
        Token::OrSym => "'|'".to_string(),
        Token::NotSym => "'!'".to_string(),
    }
}

/// Parse a SAS-style filter expression string into a reusable AST.
pub fn parse_filter_expr(input: &str) -> Result<FilterExpr, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("筛选表达式为空".to_string());
    }
    let tokens = tokenize(trimmed)?;
    if tokens.is_empty() {
        return Err("筛选表达式为空".to_string());
    }
    let mut parser = Parser::new(tokens);
    let root = parser.parse_root()?;
    Ok(FilterExpr {
        raw: trimmed.to_string(),
        root,
    })
}

// ===== Compiled Parallel Row Evaluator =====

const NUM_EPS: f64 = 1e-11;

pub(crate) enum CompiledExpr<'a> {
    And(Box<CompiledExpr<'a>>, Box<CompiledExpr<'a>>),
    Or(Box<CompiledExpr<'a>>, Box<CompiledExpr<'a>>),
    Not(Box<CompiledExpr<'a>>),
    DictMask {
        ids: &'a [u32],
        mask: Vec<bool>,
    },
    FlatStr {
        col: &'a StringColumn,
        pred: StrPred,
    },
    Num {
        values: &'a [f64],
        missing: &'a [u8],
        pred: NumPred,
    },
    NumFormattedContains {
        values: &'a [f64],
        missing: &'a [u8],
        meta: &'a VariableMeta,
        needle_lower: String,
        negated: bool,
    },
    NumFormattedLike {
        values: &'a [f64],
        missing: &'a [u8],
        meta: &'a VariableMeta,
        pattern: Vec<char>,
        negated: bool,
    },
    ColCmpStr {
        lhs: &'a StringColumn,
        rhs: &'a StringColumn,
        op: CmpOp,
    },
    ColCmpNum {
        lhs_vals: &'a [f64],
        lhs_miss: &'a [u8],
        rhs_vals: &'a [f64],
        rhs_miss: &'a [u8],
        op: CmpOp,
    },
}

pub(crate) enum StrPred {
    Cmp(CmpOp, String),
    Contains { needle_lower: String, negated: bool },
    Like { pattern: Vec<char>, negated: bool },
    InList { items: Vec<String>, negated: bool },
    Between { low: String, high: String, negated: bool },
    IsMissing { negated: bool },
}

pub(crate) enum NumPred {
    Cmp(CmpOp, f64),
    EqMissing { tag: Option<u8>, negated: bool },
    InList { values: Vec<f64>, missing_tags: Vec<u8>, negated: bool },
    Between { low: f64, high: f64, negated: bool },
    IsMissing { negated: bool },
}

impl<'a> CompiledExpr<'a> {
    pub(crate) fn compile(table: &'a ColumnarTable, expr: &FilterExpr) -> Result<Self, String> {
        let mut col_map: HashMap<String, usize> = HashMap::with_capacity(table.variables.len());
        for (idx, meta) in table.variables.iter().enumerate() {
            col_map.insert(meta.name.to_ascii_lowercase(), idx);
        }
        compile_node(table, &col_map, &expr.root)
    }

    #[inline]
    pub(crate) fn matches(&self, row: usize) -> bool {
        match self {
            Self::And(a, b) => a.matches(row) && b.matches(row),
            Self::Or(a, b) => a.matches(row) || b.matches(row),
            Self::Not(a) => !a.matches(row),
            Self::DictMask { ids, mask } => mask[ids[row] as usize],
            Self::FlatStr { col, pred } => eval_str_pred(col.get_str(row), pred),
            Self::Num {
                values,
                missing,
                pred,
            } => eval_num_pred(values[row], missing[row], pred),
            Self::NumFormattedContains {
                values,
                missing,
                meta,
                needle_lower,
                negated,
            } => {
                let s = if missing[row] == MISSING_VALID {
                    format_numeric_value(values[row], meta)
                } else {
                    crate::sas_format::format_missing_tag(missing[row])
                };
                let hit = if needle_lower.is_empty() {
                    true
                } else {
                    s.to_lowercase().contains(needle_lower.as_str())
                };
                if *negated { !hit } else { hit }
            }
            Self::NumFormattedLike {
                values,
                missing,
                meta,
                pattern,
                negated,
            } => {
                let s = if missing[row] == MISSING_VALID {
                    format_numeric_value(values[row], meta)
                } else {
                    crate::sas_format::format_missing_tag(missing[row])
                };
                let hit = sql_like_match(&s.to_lowercase(), pattern);
                if *negated { !hit } else { hit }
            }
            Self::ColCmpStr { lhs, rhs, op } => {
                eval_str_cmp(lhs.get_str(row), rhs.get_str(row), *op)
            }
            Self::ColCmpNum {
                lhs_vals,
                lhs_miss,
                rhs_vals,
                rhs_miss,
                op,
            } => {
                let lm = lhs_miss[row];
                let rm = rhs_miss[row];
                match op {
                    CmpOp::Eq => {
                        if lm == MISSING_VALID && rm == MISSING_VALID {
                            (lhs_vals[row] - rhs_vals[row]).abs() <= NUM_EPS
                        } else {
                            lm == rm
                        }
                    }
                    CmpOp::Ne => {
                        if lm == MISSING_VALID && rm == MISSING_VALID {
                            (lhs_vals[row] - rhs_vals[row]).abs() > NUM_EPS
                        } else {
                            lm != rm
                        }
                    }
                    CmpOp::Gt => lm == MISSING_VALID && rm == MISSING_VALID && lhs_vals[row] > rhs_vals[row] + NUM_EPS,
                    CmpOp::Ge => lm == MISSING_VALID && rm == MISSING_VALID && lhs_vals[row] >= rhs_vals[row] - NUM_EPS,
                    CmpOp::Lt => lm == MISSING_VALID && rm == MISSING_VALID && lhs_vals[row] < rhs_vals[row] - NUM_EPS,
                    CmpOp::Le => lm == MISSING_VALID && rm == MISSING_VALID && lhs_vals[row] <= rhs_vals[row] + NUM_EPS,
                }
            }
        }
    }
}

/// Validate a parsed `FilterExpr` against `table`'s variables and types without executing it.
pub fn validate_filter_expr(table: &ColumnarTable, expr: &FilterExpr) -> Result<(), String> {
    CompiledExpr::compile(table, expr).map(|_| ())
}

fn resolve_col(col_map: &HashMap<String, usize>, name: &str) -> Result<usize, String> {
    col_map
        .get(&name.to_ascii_lowercase())
        .copied()
        .ok_or_else(|| format!("未找到变量: {name}"))
}

fn compile_str_leaf<'a>(sc: &'a StringColumn, pred: StrPred) -> CompiledExpr<'a> {
    match sc {
        StringColumn::Dict { dict, ids, .. } => {
            let mask: Vec<bool> = dict.iter().map(|v| eval_str_pred(v, &pred)).collect();
            CompiledExpr::DictMask { ids, mask }
        }
        StringColumn::Flat { .. } => CompiledExpr::FlatStr { col: sc, pred },
    }
}

fn literal_to_string(lit: &Literal) -> String {
    match lit {
        Literal::Str(s)
        | Literal::DateLit(s)
        | Literal::DateTimeLit(s)
        | Literal::TimeLit(s)
        | Literal::Ident(s) => s.clone(),
        Literal::Num(v) => crate::sas_format::format_plain_number(*v, None),
        Literal::Missing(_) => String::new(),
    }
}

enum NumLitValue {
    Number(f64),
    Missing(Option<u8>),
}

fn literal_to_numeric(lit: &Literal, meta: &VariableMeta) -> Result<NumLitValue, String> {
    match lit {
        Literal::Num(v) => Ok(NumLitValue::Number(*v)),
        Literal::Missing(tag) => Ok(NumLitValue::Missing(*tag)),
        Literal::Str(s) => {
            let t = s.trim();
            if t.is_empty() || t == "." {
                return Ok(NumLitValue::Missing(None));
            }
            parse_numeric_or_date_input(t, meta.date_kind)
                .map(NumLitValue::Number)
                .ok_or_else(|| format!("变量 '{}' 为数值型，无法解析比较值 \"{}\"", meta.name, s))
        }
        Literal::DateLit(s) => {
            let dk = if meta.date_kind.is_temporal() {
                meta.date_kind
            } else {
                SasDateKind::Date
            };
            parse_numeric_or_date_input(s, dk)
                .map(NumLitValue::Number)
                .ok_or_else(|| format!("无法解析 SAS 日期常量 '{s}'d"))
        }
        Literal::DateTimeLit(s) => {
            let dk = if matches!(meta.date_kind, SasDateKind::DateTime | SasDateKind::DateTimeSas) {
                meta.date_kind
            } else {
                SasDateKind::DateTime
            };
            parse_numeric_or_date_input(s, dk)
                .map(NumLitValue::Number)
                .ok_or_else(|| format!("无法解析 SAS 日期时间常量 '{s}'dt"))
        }
        Literal::TimeLit(s) => parse_numeric_or_date_input(s, SasDateKind::Time)
            .map(NumLitValue::Number)
            .ok_or_else(|| format!("无法解析 SAS 时间常量 '{s}'t")),
        Literal::Ident(w) => Err(format!(
            "变量 '{}' 为数值型，无法识别右侧标识符 '{}'",
            meta.name, w
        )),
    }
}

fn compile_node<'a>(
    table: &'a ColumnarTable,
    col_map: &HashMap<String, usize>,
    node: &ExprNode,
) -> Result<CompiledExpr<'a>, String> {
    match node {
        ExprNode::And(a, b) => Ok(CompiledExpr::And(
            Box::new(compile_node(table, col_map, a)?),
            Box::new(compile_node(table, col_map, b)?),
        )),
        ExprNode::Or(a, b) => Ok(CompiledExpr::Or(
            Box::new(compile_node(table, col_map, a)?),
            Box::new(compile_node(table, col_map, b)?),
        )),
        ExprNode::Not(a) => Ok(CompiledExpr::Not(Box::new(compile_node(table, col_map, a)?))),
        ExprNode::IsMissing { col, negated } => {
            let idx = resolve_col(col_map, col)?;
            match &table.columns[idx] {
                ColumnData::String(sc) => {
                    Ok(compile_str_leaf(sc, StrPred::IsMissing { negated: *negated }))
                }
                ColumnData::Numeric(nc) => Ok(CompiledExpr::Num {
                    values: &nc.values,
                    missing: &nc.missing,
                    pred: NumPred::IsMissing { negated: *negated },
                }),
            }
        }
        ExprNode::Contains {
            col,
            needle,
            negated,
        } => {
            let idx = resolve_col(col_map, col)?;
            let needle_lower = needle.to_lowercase();
            match &table.columns[idx] {
                ColumnData::String(sc) => Ok(compile_str_leaf(
                    sc,
                    StrPred::Contains {
                        needle_lower,
                        negated: *negated,
                    },
                )),
                ColumnData::Numeric(nc) => Ok(CompiledExpr::NumFormattedContains {
                    values: &nc.values,
                    missing: &nc.missing,
                    meta: &table.variables[idx],
                    needle_lower,
                    negated: *negated,
                }),
            }
        }
        ExprNode::Like {
            col,
            pattern,
            negated,
        } => {
            let idx = resolve_col(col_map, col)?;
            let pat_chars: Vec<char> = pattern.to_lowercase().chars().collect();
            match &table.columns[idx] {
                ColumnData::String(sc) => Ok(compile_str_leaf(
                    sc,
                    StrPred::Like {
                        pattern: pat_chars,
                        negated: *negated,
                    },
                )),
                ColumnData::Numeric(nc) => Ok(CompiledExpr::NumFormattedLike {
                    values: &nc.values,
                    missing: &nc.missing,
                    meta: &table.variables[idx],
                    pattern: pat_chars,
                    negated: *negated,
                }),
            }
        }
        ExprNode::InList {
            col,
            items,
            negated,
        } => {
            let idx = resolve_col(col_map, col)?;
            let meta = &table.variables[idx];
            match &table.columns[idx] {
                ColumnData::String(sc) => {
                    let vals = items.iter().map(literal_to_string).collect();
                    Ok(compile_str_leaf(
                        sc,
                        StrPred::InList {
                            items: vals,
                            negated: *negated,
                        },
                    ))
                }
                ColumnData::Numeric(nc) => {
                    let mut values = Vec::new();
                    let mut missing_tags = Vec::new();
                    for lit in items {
                        match literal_to_numeric(lit, meta)? {
                            NumLitValue::Number(v) => values.push(v),
                            NumLitValue::Missing(None) => missing_tags.push(MISSING_SYSTEM),
                            NumLitValue::Missing(Some(t)) => missing_tags.push(t),
                        }
                    }
                    Ok(CompiledExpr::Num {
                        values: &nc.values,
                        missing: &nc.missing,
                        pred: NumPred::InList {
                            values,
                            missing_tags,
                            negated: *negated,
                        },
                    })
                }
            }
        }
        ExprNode::Between {
            col,
            low,
            high,
            negated,
        } => {
            let idx = resolve_col(col_map, col)?;
            let meta = &table.variables[idx];
            match &table.columns[idx] {
                ColumnData::String(sc) => {
                    let a = literal_to_string(low);
                    let b = literal_to_string(high);
                    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                    Ok(compile_str_leaf(
                        sc,
                        StrPred::Between {
                            low: lo,
                            high: hi,
                            negated: *negated,
                        },
                    ))
                }
                ColumnData::Numeric(nc) => {
                    let NumLitValue::Number(a) = literal_to_numeric(low, meta)? else {
                        return Err(format!("'{} BETWEEN' 下界必须为有效数值/日期", meta.name));
                    };
                    let NumLitValue::Number(b) = literal_to_numeric(high, meta)? else {
                        return Err(format!("'{} BETWEEN' 上界必须为有效数值/日期", meta.name));
                    };
                    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                    Ok(CompiledExpr::Num {
                        values: &nc.values,
                        missing: &nc.missing,
                        pred: NumPred::Between {
                            low: lo,
                            high: hi,
                            negated: *negated,
                        },
                    })
                }
            }
        }
        ExprNode::Cmp { col, op, rhs } => {
            let idx = resolve_col(col_map, col)?;
            let meta = &table.variables[idx];
            let LiteralOrCol::Lit(lit) = rhs;

            // Column-to-column comparison if RHS is an unquoted identifier matching an existing variable
            if let Literal::Ident(rhs_name) = lit {
                if let Some(&rhs_idx) = col_map.get(&rhs_name.to_ascii_lowercase()) {
                    let rhs_meta = &table.variables[rhs_idx];
                    if meta.var_type != rhs_meta.var_type {
                        return Err(format!(
                            "变量 '{}' ({}) 与 '{}' ({}) 类型不同，无法直接比较",
                            meta.name,
                            meta.var_type.short_label(),
                            rhs_meta.name,
                            rhs_meta.var_type.short_label()
                        ));
                    }
                    return match (&table.columns[idx], &table.columns[rhs_idx]) {
                        (ColumnData::String(l), ColumnData::String(r)) => Ok(CompiledExpr::ColCmpStr {
                            lhs: l,
                            rhs: r,
                            op: *op,
                        }),
                        (ColumnData::Numeric(l), ColumnData::Numeric(r)) => Ok(CompiledExpr::ColCmpNum {
                            lhs_vals: &l.values,
                            lhs_miss: &l.missing,
                            rhs_vals: &r.values,
                            rhs_miss: &r.missing,
                            op: *op,
                        }),
                        _ => unreachable!(),
                    };
                }
            }

            match &table.columns[idx] {
                ColumnData::String(sc) => {
                    let s = literal_to_string(lit);
                    Ok(compile_str_leaf(sc, StrPred::Cmp(*op, s)))
                }
                ColumnData::Numeric(nc) => match literal_to_numeric(lit, meta)? {
                    NumLitValue::Number(v) => Ok(CompiledExpr::Num {
                        values: &nc.values,
                        missing: &nc.missing,
                        pred: NumPred::Cmp(*op, v),
                    }),
                    NumLitValue::Missing(tag) => match op {
                        CmpOp::Eq => Ok(CompiledExpr::Num {
                            values: &nc.values,
                            missing: &nc.missing,
                            pred: NumPred::EqMissing {
                                tag,
                                negated: false,
                            },
                        }),
                        CmpOp::Ne => Ok(CompiledExpr::Num {
                            values: &nc.values,
                            missing: &nc.missing,
                            pred: NumPred::EqMissing { tag, negated: true },
                        }),
                        _ => Err(format!(
                            "缺失值不支持该大小比较，请使用 = . / != . / IS MISSING / IS NOT MISSING"
                        )),
                    },
                },
            }
        }
    }
}

#[inline]
fn eval_str_cmp(val: &str, target: &str, op: CmpOp) -> bool {
    match op {
        CmpOp::Eq => val == target,
        CmpOp::Ne => val != target,
        CmpOp::Gt => !val.is_empty() && val > target,
        CmpOp::Ge => !val.is_empty() && val >= target,
        CmpOp::Lt => !val.is_empty() && val < target,
        CmpOp::Le => !val.is_empty() && val <= target,
    }
}

#[inline]
fn eval_str_pred(val: &str, pred: &StrPred) -> bool {
    match pred {
        StrPred::Cmp(op, target) => eval_str_cmp(val, target, *op),
        StrPred::Contains {
            needle_lower,
            negated,
        } => {
            let hit = if needle_lower.is_empty() {
                true
            } else {
                val.to_lowercase().contains(needle_lower.as_str())
            };
            if *negated { !hit } else { hit }
        }
        StrPred::Like { pattern, negated } => {
            let hit = sql_like_match(&val.to_lowercase(), pattern);
            if *negated { !hit } else { hit }
        }
        StrPred::InList { items, negated } => {
            let hit = items.iter().any(|t| t == val);
            if *negated { !hit } else { hit }
        }
        StrPred::Between { low, high, negated } => {
            let hit = !val.is_empty() && val >= low.as_str() && val <= high.as_str();
            if *negated { !hit } else { hit }
        }
        StrPred::IsMissing { negated } => {
            let is_miss = val.is_empty();
            if *negated { !is_miss } else { is_miss }
        }
    }
}

#[inline]
fn eval_num_pred(val: f64, miss: u8, pred: &NumPred) -> bool {
    match pred {
        NumPred::Cmp(op, target) => match op {
            CmpOp::Eq => miss == MISSING_VALID && (val - *target).abs() <= NUM_EPS,
            CmpOp::Ne => miss != MISSING_VALID || (val - *target).abs() > NUM_EPS,
            CmpOp::Gt => miss == MISSING_VALID && val > *target + NUM_EPS,
            CmpOp::Ge => miss == MISSING_VALID && val >= *target - NUM_EPS,
            CmpOp::Lt => miss == MISSING_VALID && val < *target - NUM_EPS,
            CmpOp::Le => miss == MISSING_VALID && val <= *target + NUM_EPS,
        },
        NumPred::EqMissing { tag, negated } => {
            let hit = match tag {
                None => miss == MISSING_SYSTEM,
                Some(t) => miss == *t,
            };
            if *negated { !hit } else { hit }
        }
        NumPred::InList {
            values,
            missing_tags,
            negated,
        } => {
            let hit = if miss == MISSING_VALID {
                values.iter().any(|t| (val - *t).abs() <= NUM_EPS)
            } else {
                missing_tags.contains(&miss)
            };
            if *negated { !hit } else { hit }
        }
        NumPred::Between { low, high, negated } => {
            let hit = miss == MISSING_VALID && val >= *low - NUM_EPS && val <= *high + NUM_EPS;
            if *negated { !hit } else { hit }
        }
        NumPred::IsMissing { negated } => {
            let is_miss = miss != MISSING_VALID;
            if *negated { !is_miss } else { is_miss }
        }
    }
}

/// Iterative SQL/SAS `LIKE` matcher (`%` = any 0+ chars, `_` = any 1 char).
fn sql_like_match(text: &str, pat: &[char]) -> bool {
    let txt: Vec<char> = text.chars().collect();
    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < txt.len() {
        if pi < pat.len() && (pat[pi] == '_' || pat[pi] == txt[ti]) {
            ti += 1;
            pi += 1;
        } else if pi < pat.len() && pat[pi] == '%' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == '%' {
        pi += 1;
    }
    pi == pat.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::column::NumericColumn;
    use crate::query::{compute_visible_rows, ViewQuery};
    use crate::types::{DatasetMetadata, EncodingChoice, SasFormatKind, VarType};
    use std::path::PathBuf;

    fn sample_lb_table() -> ColumnarTable {
        let str_var = |index: usize, name: &str| VariableMeta {
            index,
            name: name.into(),
            label: String::new(),
            format: String::new(),
            var_type: VarType::String,
            storage_width: 32,
            display_width: 16,
            date_kind: SasDateKind::None,
            decimal_places: None,
        };
        let num_var = |index: usize, name: &str, date_kind: SasDateKind| VariableMeta {
            index,
            name: name.into(),
            label: String::new(),
            format: String::new(),
            var_type: VarType::Numeric,
            storage_width: 8,
            display_width: 8,
            date_kind,
            decimal_places: None,
        };

        let mut visit = StringColumn::with_capacity(5);
        for s in ["筛选期", "计划外访视 1", "计划外访视 2", "第 2 周", ""] {
            visit.push_str(s);
        }
        let mut lborres = StringColumn::with_capacity(5);
        for s in ["10", "10", "25", "10", ""] {
            lborres.push_str(s);
        }
        let mut aval = NumericColumn::with_capacity(5);
        aval.push_valid(10.0);
        aval.push_valid(10.0);
        aval.push_valid(25.0);
        aval.push_tagged_missing(b'A');
        aval.push_system_missing();

        let mut base = NumericColumn::with_capacity(5);
        base.push_valid(12.0);
        base.push_valid(8.0);
        base.push_valid(20.0);
        base.push_valid(5.0);
        base.push_valid(5.0);

        let mut lbdt = NumericColumn::with_capacity(5);
        // 23742 = 2025-01-01
        for d in [23742.0, 23750.0, 23760.0, 23770.0, 23780.0] {
            lbdt.push_valid(d);
        }

        ColumnarTable {
            metadata: DatasetMetadata {
                path: PathBuf::from("lb.sas7bdat"),
                format_kind: SasFormatKind::Sas7bdat,
                table_name: "LB".into(),
                file_label: String::new(),
                file_encoding: "UTF-8".into(),
                encoding_choice: EncodingChoice::Utf8,
                declared_row_count: 5,
                is_64bit: true,
                compression: "None".into(),
                file_size_bytes: 256,
                file_modified: None,
            },
            variables: vec![
                str_var(0, "VISIT"),
                str_var(1, "LBORRES"),
                num_var(2, "AVAL", SasDateKind::None),
                num_var(3, "BASE", SasDateKind::None),
                num_var(4, "LBDT", SasDateKind::Date),
            ],
            columns: vec![
                ColumnData::String(visit),
                ColumnData::String(lborres),
                ColumnData::Numeric(aval),
                ColumnData::Numeric(base),
                ColumnData::Numeric(lbdt),
            ],
            row_count: 5,
            load_elapsed_ms: 0,
            is_complete: true,
        }
    }

    fn eval(table: &ColumnarTable, raw: &str) -> Vec<u32> {
        let expr = parse_filter_expr(raw).unwrap_or_else(|e| panic!("parse '{raw}' failed: {e}"));
        validate_filter_expr(table, &expr)
            .unwrap_or_else(|e| panic!("validate '{raw}' failed: {e}"));
        let mut q = ViewQuery::default();
        q.expr_filter = Some(expr);
        compute_visible_rows(table, &q)
    }

    #[test]
    fn test_issue_8_exact_sas_where_expression_with_curly_quotes() {
        let table = sample_lb_table();
        // Exact user example from Issue #8 (including Chinese curly quotes “10” and lowercase `lborres`)
        assert_eq!(eval(&table, "VISIT?\"计划外\" and lborres EQ “10”"), vec![1]);
        // Optional SAS `where ...;` wrapper and `&`
        assert_eq!(
            eval(&table, "where VISIT contains '计划外' & LBORRES = '10';"),
            vec![1]
        );
    }

    #[test]
    fn test_boolean_precedence_parens_not_in_between_like_missing_dates_col_cmp() {
        let table = sample_lb_table();

        // OR / AND / parentheses / NOT
        assert_eq!(
            eval(&table, "(VISIT?\"计划外\" and AVAL >= 20) or VISIT = \"筛选期\""),
            vec![0, 2]
        );
        assert_eq!(eval(&table, "not (VISIT?\"计划外\")"), vec![0, 3, 4]);
        assert_eq!(eval(&table, "VISIT not contains \"计划外\""), vec![0, 3, 4]);
        assert_eq!(eval(&table, "VISIT ^? \"计划外\""), vec![0, 3, 4]);

        // IN list (comma-separated AND SAS space-separated)
        assert_eq!(eval(&table, "LBORRES in ('10', '25')"), vec![0, 1, 2, 3]);
        assert_eq!(eval(&table, "AVAL in (10 .A)"), vec![0, 1, 3]);
        assert_eq!(eval(&table, "AVAL not in (10, 25)"), vec![3, 4]);

        // BETWEEN
        assert_eq!(eval(&table, "AVAL between 10 and 25"), vec![0, 1, 2]);
        assert_eq!(eval(&table, "AVAL not between 15 and 30"), vec![0, 1, 3, 4]);

        // LIKE
        assert_eq!(eval(&table, "VISIT like \"计划外%1\""), vec![1]);

        // Missing / null / tagged missing
        assert_eq!(eval(&table, "AVAL is missing"), vec![3, 4]);
        assert_eq!(eval(&table, "AVAL is not missing"), vec![0, 1, 2]);
        assert_eq!(eval(&table, "AVAL = ."), vec![4]);
        assert_eq!(eval(&table, "AVAL = .A"), vec![3]);
        assert_eq!(eval(&table, "VISIT is missing"), vec![4]);

        // SAS date literal & ISO date comparison
        assert_eq!(eval(&table, "LBDT >= '09JAN2025'd"), vec![1, 2, 3, 4]);
        assert_eq!(
            eval(&table, "LBDT between \"2025-01-01\" and \"2025-01-10\""),
            vec![0, 1]
        );

        // Column-to-column comparison (AVAL > BASE)
        assert_eq!(eval(&table, "AVAL > BASE"), vec![1, 2]);
    }

    #[test]
    fn test_invalid_expressions_return_clear_errors() {
        let table = sample_lb_table();
        assert!(parse_filter_expr("VISIT = \"unclosed").is_err());
        assert!(parse_filter_expr("VISIT").is_err());
        let bad_col = parse_filter_expr("NO_SUCH_VAR = 1").unwrap();
        assert!(validate_filter_expr(&table, &bad_col).is_err());
        let bad_num = parse_filter_expr("AVAL = \"abc\"").unwrap();
        assert!(validate_filter_expr(&table, &bad_num).is_err());
    }
}
