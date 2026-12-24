//! Property lists in XML, the way macOS writes them, also inside its kernel.

use std::collections::HashMap;

/// Deeper than anything a Mac writes. A crafted list must not use up the stack.
const MOST_LEVELS: u32 = 32;

enum Value {
    Dict(Vec<(String, usize)>),
    Array(Vec<usize>),
    Text(String),
    Number(u64),
    Data(Vec<u8>),
    Other,
}

/// The kernel writes equal values only once and refers to them afterwards. So all of them are
/// kept in one place and have a number.
pub struct Plist {
    values: Vec<Value>,
    top: usize,
}

/// One value in a list.
#[derive(Clone, Copy)]
pub struct Item<'a> {
    list: &'a Plist,
    at: usize,
}

impl Plist {
    /// `None` if it is not a property list, or if it is cut off.
    pub fn parse(text: &str) -> Option<Plist> {
        let mut p = Parser { rest: text, values: Vec::new(), named: HashMap::new() };
        let first = p.tag()?;
        let top = p.value(&first, 0)?;
        Some(Plist { values: p.values, top })
    }

    pub fn top(&self) -> Item<'_> {
        Item { list: self, at: self.top }
    }
}

impl<'a> Item<'a> {
    fn value(self) -> &'a Value {
        &self.list.values[self.at]
    }
    pub fn get(self, key: &str) -> Option<Item<'a>> {
        let Value::Dict(d) = self.value() else { return None };
        d.iter().find(|(k, _)| k == key).map(|&(_, at)| Item { at, ..self })
    }
    /// The values in an array. Nothing if it is something else.
    pub fn items(self) -> impl Iterator<Item = Item<'a>> {
        let list = if let Value::Array(a) = self.value() { &a[..] } else { &[] };
        list.iter().map(move |&at| Item { at, ..self })
    }
    pub fn text(self) -> Option<&'a str> {
        if let Value::Text(t) = self.value() { Some(t) } else { None }
    }
    pub fn number(self) -> Option<u64> {
        if let Value::Number(n) = self.value() { Some(*n) } else { None }
    }
    pub fn data(self) -> Option<&'a [u8]> {
        if let Value::Data(d) = self.value() { Some(d) } else { None }
    }
}

struct Tag<'a> {
    /// Starts with a slash if something ends here.
    name: &'a str,
    attributes: &'a str,
    /// There is nothing inside, and no tag for its end.
    empty: bool,
}

impl<'a> Tag<'a> {
    fn attribute(&self, name: &str) -> Option<&'a str> {
        let mut words = self.attributes.split_whitespace().filter_map(|w| w.split_once('='));
        words.find(|w| w.0 == name).map(|w| w.1.trim_matches('"'))
    }
}

struct Parser<'a> {
    rest: &'a str,
    values: Vec<Value>,
    /// Values that something can refer to.
    named: HashMap<&'a str, usize>,
}

impl<'a> Parser<'a> {
    /// Goes to the next tag that means something.
    fn tag(&mut self) -> Option<Tag<'a>> {
        loop {
            let (tag, rest) = self.rest.split_once('<')?.1.split_once('>')?;
            self.rest = rest;
            if !tag.starts_with(['?', '!']) {
                let empty = tag.ends_with('/');
                let tag = tag.trim_end_matches('/');
                let (name, attributes) = tag.split_once(char::is_whitespace).unwrap_or((tag, ""));
                return Some(Tag { name, attributes, empty });
            }
        }
    }

    /// The next element inside of another one. `None` at the end of that one.
    fn inside(&mut self, tag: &Tag) -> Option<Option<Tag<'a>>> {
        if tag.empty {
            return Some(None);
        }
        let next = self.tag()?;
        Some((!next.name.starts_with('/')).then_some(next))
    }

    /// Everything up to the end of an element without others inside.
    fn text(&mut self, tag: &Tag) -> Option<String> {
        if tag.empty {
            return Some(String::new());
        }
        let (text, rest) = self.rest.split_once("</")?;
        self.rest = rest.split_once('>')?.1;
        let mut text = text.to_string();
        if text.contains('&') {
            for (from, to) in [("&lt;", "<"), ("&gt;", ">"), ("&quot;", "\""), ("&apos;", "'"), ("&amp;", "&")] {
                text = text.replace(from, to);
            }
        }
        Some(text)
    }

    /// Reads the value that starts with `tag` and returns its number.
    fn value(&mut self, tag: &Tag<'a>, level: u32) -> Option<usize> {
        if level > MOST_LEVELS {
            return None;
        }
        let value = match tag.name {
            "plist" => {
                let first = self.tag()?;
                return self.value(&first, level + 1);
            }
            "reference" => return self.named.get(tag.attribute("IDREF")?).copied(),
            "dict" => {
                let mut dict = Vec::new();
                while let Some(key) = self.inside(tag)? {
                    if key.name != "key" {
                        return None;
                    }
                    let name = self.text(&key)?;
                    let value = self.tag()?;
                    dict.push((name, self.value(&value, level + 1)?));
                }
                Value::Dict(dict)
            }
            "array" | "set" => {
                let mut array = Vec::new();
                while let Some(value) = self.inside(tag)? {
                    array.push(self.value(&value, level + 1)?);
                }
                Value::Array(array)
            }
            "string" => Value::Text(self.text(tag)?),
            "integer" => {
                let text = self.text(tag)?;
                let text = text.trim();
                let number = match text.strip_prefix("0x") {
                    Some(hex) => u64::from_str_radix(hex, 16),
                    None => text.parse(),
                };
                number.map_or(Value::Other, Value::Number)
            }
            "data" => Value::Data(decode(&self.text(tag)?)?),
            name if name.starts_with('/') => return None,
            _ => {
                self.text(tag)?;
                Value::Other
            }
        };
        self.values.push(value);
        let at = self.values.len() - 1;
        if let Some(name) = tag.attribute("ID") {
            self.named.insert(name, at);
        }
        Some(at)
    }
}

/// Decodes base64.
fn decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let (mut bits, mut count) = (0u32, 0);
    for c in text.bytes().filter(|c| !c.is_ascii_whitespace()).take_while(|&c| c != b'=') {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = bits << 6 | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_of_the_kernel_refer_to_earlier_values() {
        let p = Plist::parse(
            r#"<dict ID="0"><key>Users</key><array ID="1"><dict ID="2"><key>Hint</key><string ID="3">a &lt;b&gt; &amp;amp; "c"</string>
            <key>Name</key><reference IDREF="3"/><key>Empty</key><string ID="4"></string></dict><reference IDREF="2"/></array>
            <key>One</key><integer size="32" ID="5">0x1f</integer><key>Again</key><reference IDREF="5"/>
            <key>Key</key><data ID="6">AAEC/+8=</data><key>Yes</key><true/><key>Last</key><string/></dict>"#,
        )
        .unwrap();
        let top = p.top();
        let users: Vec<_> = top.get("Users").unwrap().items().collect();
        assert_eq!(users.len(), 2);
        for u in users {
            assert_eq!(u.get("Name").unwrap().text(), Some("a <b> &amp; \"c\""));
            assert_eq!(u.get("Empty").unwrap().text(), Some(""));
            assert!(u.get("Other").is_none());
        }
        assert_eq!(top.get("Again").unwrap().number(), Some(31));
        assert_eq!(top.get("Key").unwrap().data(), Some(&[0, 1, 2, 255, 239][..]));
        assert_eq!(top.get("Yes").unwrap().number(), None);
        assert_eq!(top.get("Last").unwrap().text(), Some(""));
        assert_eq!(top.get("One").unwrap().items().count(), 0);
    }

    #[test]
    fn ordinary_lists() {
        let p = Plist::parse(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"x.dtd\">\n\
            <plist version=\"1.0\">\n<dict>\n\t<key>Count</key>\n\t<integer>42</integer>\n\t<key>Data</key>\n\t<data>\n\tSGFs\n\tbG8=\n\t</data>\n\
            \t<key>Less</key>\n\t<integer>-1</integer>\n</dict>\n</plist>\n",
        )
        .unwrap();
        assert_eq!(p.top().get("Count").unwrap().number(), Some(42));
        assert_eq!(p.top().get("Data").unwrap().data(), Some(&b"Hallo"[..]));
        assert_eq!(p.top().get("Less").unwrap().number(), None);
    }

    #[test]
    fn broken_lists() {
        let deep = "<array>".repeat(100_000);
        let all = [
            "", "x", "<", "<dict>", "<dict><key>a</key></dict>", "<dict><string>a</string></dict>", "<array><string>a</array>",
            "<reference IDREF=\"1\"/>", "<reference/>", "<array ID=\"1\"><reference IDREF=\"1\"/></array>", "<data>?</data>", "</array>", &deep,
        ];
        for (i, text) in all.into_iter().enumerate() {
            assert!(Plist::parse(text).is_none(), "{i}");
        }
    }
}
