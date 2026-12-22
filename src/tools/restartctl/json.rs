//! A READER OF ITS OWN for what the tool prints: what is checked is the text a program gets, coloured as `--json` colours it.

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Json {
	Null,
	Is(bool),
	Number(String),
	Text(String),
	List(Vec<Json>),
	Map(Vec<(String, Json)>),
}

impl Json {
	pub fn read(text: &str) -> Json {
		let mut plain = String::new();
		let mut parts = text.split('\x1b');
		plain.push_str(parts.next().unwrap());
		for part in parts {
			plain.push_str(part.split_once('m').expect("a colour ends").1);
		}
		let mut left = plain.trim_end();
		let read = Json::value(&mut left);
		assert_eq!(left, "", "something follows the document");
		read
	}

	fn value(left: &mut &str) -> Json {
		*left = left.trim_start();
		let first = left.chars().next().expect("the document ends in the middle");
		match first {
			'{' => Json::Map(Json::several(left, '}', |left| {
				let Json::Text(key) = Json::value(left) else { panic!("a key is a text, at {left}") };
				Json::eat(left, ':');
				(key, Json::value(left))
			})),
			'[' => Json::List(Json::several(left, ']', Json::value)),
			'"' => {
				let mut text = String::new();
				let mut chars = left.char_indices().skip(1);
				loop {
					match chars.next().expect("a text ends").1 {
						'"' => break,
						'\\' => text.push(match chars.next().unwrap().1 {
							'n' => '\n',
							't' => '\t',
							'u' => char::from_u32(u32::from_str_radix(&chars.by_ref().take(4).map(|(_, digit)| digit).collect::<String>(), 16).unwrap()).unwrap(),
							other => other,
						}),
						other => text.push(other),
					}
				}
				*left = chars.next().map_or("", |(at, _)| &left[at..]);
				Json::Text(text)
			}
			_ => {
				let end = left.find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '.')).unwrap_or(left.len());
				let (word, rest) = left.split_at(end);
				*left = rest;
				match word {
					"null" => Json::Null,
					"true" | "false" => Json::Is(word == "true"),
					_ => {
						assert!(word.parse::<f64>().is_ok(), "`{word}` is nothing");
						Json::Number(String::from(word))
					}
				}
			}
		}
	}

	fn eat(left: &mut &str, what: char) {
		*left = left.trim_start().strip_prefix(what).unwrap_or_else(|| panic!("a `{what}` belongs before {}", &left[..left.len().min(80)]));
	}

	fn several<T>(left: &mut &str, end: char, mut one: impl FnMut(&mut &str) -> T) -> Vec<T> {
		*left = &left[1..];
		let mut read = Vec::new();
		loop {
			if let Some(rest) = left.trim_start().strip_prefix(end) {
				*left = rest;
				return read;
			}
			if !read.is_empty() {
				Json::eat(left, ',');
			}
			read.push(one(left));
		}
	}

	pub fn get(&self, key: &str) -> Option<&Json> {
		let Json::Map(held) = self else { panic!("{key} is asked of {self:?}") };
		held.iter().find(|(name, _)| name == key).map(|(_, value)| value)
	}

	pub fn at(&self, key: &str) -> &Json {
		self.get(key).unwrap_or_else(|| panic!("there is no {key} in {self:?}"))
	}

	pub fn list(&self) -> &[Json] {
		let Json::List(held) = self else { panic!("{self:?} is not a list") };
		held
	}

	pub fn text(&self) -> &str {
		let Json::Text(held) = self else { panic!("{self:?} is not a text") };
		held
	}

	pub fn number(&self) -> u64 {
		let Json::Number(held) = self else { panic!("{self:?} is not a number") };
		held.parse().unwrap()
	}
}
