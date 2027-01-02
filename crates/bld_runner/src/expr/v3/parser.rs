#![allow(dead_code)]

use anyhow::Result;
use pest::{Parser, iterators::Pairs};
use pest_derive::Parser;
use regex::Regex;

pub const EXPR_REGEX: &str = r"\$\{\{\s*.*?\s*\}\}";

#[derive(Parser)]
#[grammar = "grammar/expr_v3.pest"]
pub struct ExprParser;

pub fn new_regex() -> Result<Regex> {
    Ok(Regex::new(EXPR_REGEX)?)
}

fn collect_object_refs(pairs: Pairs<Rule>, root: &str, result: &mut Vec<String>) {
    for pair in pairs {
        if pair.as_rule() == Rule::Object {
            let mut parts = pair.into_inner();
            let Some(first) = parts.next() else {
                continue;
            };
            if first.as_str() != root {
                continue;
            }
            if let Some(second) = parts.next()
                && second.as_rule() == Rule::ObjectPart
            {
                result.push(second.as_str().to_string());
            }
        } else {
            collect_object_refs(pair.into_inner(), root, result);
        }
    }
}

/// The names that the expressions of a value read from the object `root`, for example
/// `first` for `${{ inputs.first }}` when `root` is `inputs`.
pub fn object_refs(regex: &Regex, value: &str, root: &str) -> Vec<String> {
    let mut result = Vec::new();
    for entry in regex.find_iter(value) {
        let Ok(pairs) = ExprParser::parse(Rule::Full, entry.as_str()) else {
            continue;
        };
        collect_object_refs(pairs, root, &mut result);
    }
    result
}

fn collect_step_output_refs(pairs: Pairs<Rule>, result: &mut Vec<String>) {
    for pair in pairs {
        if pair.as_rule() == Rule::Object {
            let object = pair.as_str().trim();
            let parts: Vec<&str> = pair.into_inner().map(|x| x.as_str()).collect();
            let path = match parts.as_slice() {
                ["jobs", _, rest @ ..] => rest,
                path => path,
            };
            if let ["steps", _, "outputs", ..] = path {
                result.push(object.to_string());
            }
        } else {
            collect_step_output_refs(pair.into_inner(), result);
        }
    }
}

/// The step outputs that the expressions of a value read, for example
/// `steps.build.outputs.version`, or the same path under a job.
pub fn step_output_refs(regex: &Regex, value: &str) -> Vec<String> {
    let mut result = Vec::new();
    for entry in regex.find_iter(value) {
        let Ok(pairs) = ExprParser::parse(Rule::Full, entry.as_str()) else {
            continue;
        };
        collect_step_output_refs(pairs, &mut result);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::{ExprParser, Rule, new_regex, step_output_refs};
    use pest::Parser;

    #[test]
    fn step_output_refs_only_returns_step_outputs() {
        let regex = new_regex().unwrap();
        let data = [
            (
                "${{ steps.build.outputs.ok == \"yes\" }}",
                vec!["steps.build.outputs.ok"],
            ),
            (
                "${{ true && jobs.main.steps.build.outputs.ok }}",
                vec!["jobs.main.steps.build.outputs.ok"],
            ),
            ("${{ jobs.build.outputs.ok }}", vec![]),
            ("${{ jobs.steps.outputs.ok }}", vec![]),
            ("${{ steps.build.name == \"steps.a.outputs.b\" }}", vec![]),
        ];
        for (value, expected) in data {
            assert_eq!(step_output_refs(&regex, value), expected, "{value}");
        }
    }

    #[test]
    fn parse_equals_operator_success() {
        let data = ["==", " ==", "== ", " == "];
        for op in data {
            let Ok(pairs) = ExprParser::parse(Rule::EqualsOperator, op) else {
                panic!("unable to parse EqualsOperator");
            };
            for pair in pairs {
                let Rule::EqualsOperator = pair.as_rule() else {
                    panic!("parsed value is not a EqualsOperator rule");
                };
                assert_eq!(pair.as_span().as_str(), op);
            }
        }
    }

    #[test]
    fn parse_not_equals_operator_success() {
        let data = ["!=", " !=", "!= ", " != "];
        for op in data {
            let Ok(pairs) = ExprParser::parse(Rule::NotEqualsOperator, op) else {
                panic!("unable to parse NotEqualsOperator");
            };
            for pair in pairs {
                let Rule::NotEqualsOperator = pair.as_rule() else {
                    panic!("parsed value is not a NotEqualsOperator rule");
                };
                assert_eq!(pair.as_span().as_str(), op);
            }
        }
    }

    #[test]
    fn parse_greater_operator_success() {
        let data = [">", " >", "> ", " > "];
        for op in data {
            let Ok(pairs) = ExprParser::parse(Rule::GreaterOperator, op) else {
                panic!("unable to parse GreaterOperator");
            };
            for pair in pairs {
                let Rule::GreaterOperator = pair.as_rule() else {
                    panic!("parsed value is not a GreaterOperator rule");
                };
                assert_eq!(pair.as_span().as_str(), op);
            }
        }
    }

    #[test]
    fn parse_greater_equals_operator_success() {
        let data = [">=", " >=", ">= ", " >= "];
        for op in data {
            let Ok(pairs) = ExprParser::parse(Rule::GreaterEqualsOperator, op) else {
                panic!("unable to parse GreaterEqualsOperator");
            };
            for pair in pairs {
                let Rule::GreaterEqualsOperator = pair.as_rule() else {
                    panic!("parsed value is not a GreaterEqualsOperator rule");
                };
                assert_eq!(pair.as_span().as_str(), op);
            }
        }
    }

    #[test]
    fn parse_less_operator_success() {
        let data = ["<", " <", "< ", " < "];
        for op in data {
            let Ok(pairs) = ExprParser::parse(Rule::LessOperator, op) else {
                panic!("unable to parse LessOperator");
            };
            for pair in pairs {
                let Rule::LessOperator = pair.as_rule() else {
                    panic!("parsed value is not a LessOperator rule");
                };
                assert_eq!(pair.as_span().as_str(), op);
            }
        }
    }

    #[test]
    fn parse_less_equals_operator_success() {
        let data = ["<=", " <=", "<= ", " <= "];
        for op in data {
            let Ok(pairs) = ExprParser::parse(Rule::LessEqualsOperator, op) else {
                panic!("unable to parse LessEqualsOperator");
            };
            for pair in pairs {
                let Rule::LessEqualsOperator = pair.as_rule() else {
                    panic!("parsed value is not a LessEqualsOperator rule");
                };
                assert_eq!(pair.as_span().as_str(), op);
            }
        }
    }

    #[test]
    fn parse_and_operator_success() {
        let data = ["&&", " &&", "&& ", " && "];
        for op in data {
            let Ok(pairs) = ExprParser::parse(Rule::AndOperator, op) else {
                panic!("unable to parse AndOperator");
            };
            for pair in pairs {
                let Rule::AndOperator = pair.as_rule() else {
                    panic!("parsed value is not an AndOperator rule");
                };
                assert_eq!(pair.as_span().as_str(), op);
            }
        }
    }

    #[test]
    fn parse_or_operator_success() {
        let data = ["||", " ||", "|| ", " || "];
        for op in data {
            let Ok(pairs) = ExprParser::parse(Rule::OrOperator, op) else {
                panic!("unable to parse OrOperator");
            };
            for pair in pairs {
                let Rule::OrOperator = pair.as_rule() else {
                    panic!("parsed value is not an OrOperatorrule");
                };
                assert_eq!(pair.as_span().as_str(), op);
            }
        }
    }

    #[test]
    fn parse_number_success() {
        let data = [
            "98",
            "-98",
            "0",
            "156",
            "-156",
            "0.945",
            "-0.945",
            "140.2341",
            "-140.2341",
        ];
        for number in data {
            let Ok(pairs) = ExprParser::parse(Rule::Number, number) else {
                panic!("unable to parse Number symbol");
            };
            for pair in pairs {
                let Rule::Number = pair.as_rule() else {
                    panic!("parsed value is not a Number rule");
                };
                assert_eq!(pair.as_span().get_input(), number);
            }
        }
    }

    #[test]
    fn parse_bool_success() {
        let data = ["true", "false"];
        for boolean in data {
            let Ok(pairs) = ExprParser::parse(Rule::Boolean, boolean) else {
                panic!("unable to parse Boolean symbol");
            };
            for pair in pairs {
                let Rule::Boolean = pair.as_rule() else {
                    panic!("parsed value is not a Boolean rule");
                };
                assert_eq!(pair.as_span().as_str(), boolean);
            }
        }
    }

    #[test]
    fn parse_string_success() {
        let data = [
            "\"hellow world\"",
            "'hello world'",
            "\"\"",
            "''",
            "\"it's a test\"",
            "'say \"hi\"'",
            "\"escaped \\\"quote\\\"\"",
            "\"line\\nbreak\"",
            "\"tab\\tchar\"",
            "\"back\\\\slash\"",
            "\"unicode \\u00e9\"",
        ];
        for string in data {
            let Ok(pairs) = ExprParser::parse(Rule::String, string) else {
                panic!("unable to parse String symbol: {string}");
            };
            for pair in pairs {
                let Rule::String = pair.as_rule() else {
                    panic!("parsed value is not String rule");
                };
                assert_eq!(pair.as_span().as_str(), string);
            }
        }
    }

    #[test]
    fn parse_string_mismatched_quotes_failure() {
        let data = ["\"hello'", "'hello\""];
        for string in data {
            let pairs = ExprParser::parse(Rule::String, string);
            assert!(
                pairs.is_err() || pairs.unwrap().as_str() != string,
                "expected mismatched quotes to not fully parse as a String: {string}"
            );
        }
    }

    #[test]
    fn parse_object_success() {
        let data = [
            vec!["customer", "customer"],
            vec!["customer.name", "customer", "name"],
            vec!["customer.123", "customer", "123"],
            vec!["customer.name.to_string", "customer", "name", "to_string"],
            vec![
                "customer.name23_23.length",
                "customer",
                "name23_23",
                "length",
            ],
        ];
        for entry in data.iter() {
            let expr = entry.first().unwrap();

            let Ok(pairs) = ExprParser::parse(Rule::Object, expr) else {
                panic!("unable to parse OBJECT symbol");
            };

            let spans = &entry[1..];

            for object in pairs {
                assert_eq!(object.as_rule(), Rule::Object);
                let object_parts = object.into_inner();
                for (i, object_part) in object_parts.into_iter().enumerate() {
                    assert_eq!(object_part.as_rule(), Rule::ObjectPart);
                    assert_eq!(object_part.as_span().as_str(), spans[i]);
                    assert_eq!(object_part.into_inner().count(), 0_usize);
                }
            }
        }
    }

    #[test]
    fn parse_object_with_parens_failure() {
        let data = ["customer()", "customer.name()", "(customer)"];
        for expr in data {
            let pairs = ExprParser::parse(Rule::Object, expr);
            assert!(
                pairs.is_err() || pairs.unwrap().as_str() != expr,
                "parentheses must not be part of an object path: {expr}"
            );
        }
    }

    #[test]
    fn parse_object_with_index_success() {
        let data = [
            ("inputs.names[2]", vec!["inputs", "names"], "[2]"),
            ("outputs.values[0]", vec!["outputs", "values"], "[0]"),
        ];

        for (expr, parts, index) in data {
            let Ok(pairs) = ExprParser::parse(Rule::Object, expr) else {
                panic!("unable to parse OBJECT symbol");
            };

            for object in pairs {
                assert_eq!(object.as_rule(), Rule::Object);
                let mut object_inner = object.into_inner();

                for part in parts.iter() {
                    let object_part = object_inner.next().unwrap();
                    assert_eq!(object_part.as_rule(), Rule::ObjectPart);
                    assert_eq!(object_part.as_span().as_str(), *part);
                }

                let index_part = object_inner.next().unwrap();
                assert_eq!(index_part.as_rule(), Rule::Index);
                assert_eq!(index_part.as_span().as_str(), index);

                assert!(object_inner.next().is_none());
            }
        }
    }

    #[test]
    fn parse_array_number_success() {
        let data = ["[100, 200, 300]", "[100,200,300]", "[-1, 2.5, -3.75]"];
        for array in data {
            let Ok(pairs) = ExprParser::parse(Rule::Array, array) else {
                panic!("unable to parse Array of numbers");
            };

            for pair in pairs {
                assert_eq!(pair.as_rule(), Rule::Array);
                for element in pair.into_inner() {
                    assert_eq!(element.as_rule(), Rule::ArrayElement);
                    let inner = element.into_inner().next().unwrap();
                    assert_eq!(inner.as_rule(), Rule::Number);
                }
            }
        }
    }

    #[test]
    fn parse_array_string_success() {
        let data = ["[\"hello\", \"world\"]"];
        for array in data {
            let Ok(pairs) = ExprParser::parse(Rule::Array, array) else {
                panic!("unable to parse Array of strings");
            };

            for pair in pairs {
                assert_eq!(pair.as_rule(), Rule::Array);
                for element in pair.into_inner() {
                    assert_eq!(element.as_rule(), Rule::ArrayElement);
                    let inner = element.into_inner().next().unwrap();
                    assert_eq!(inner.as_rule(), Rule::String);
                }
            }
        }
    }

    #[test]
    fn parse_array_bool_success() {
        let data = ["[true, false, true]"];
        for array in data {
            let Ok(pairs) = ExprParser::parse(Rule::Array, array) else {
                panic!("unable to parse Array of booleans");
            };

            for pair in pairs {
                assert_eq!(pair.as_rule(), Rule::Array);
                for element in pair.into_inner() {
                    assert_eq!(element.as_rule(), Rule::ArrayElement);
                    let inner = element.into_inner().next().unwrap();
                    assert_eq!(inner.as_rule(), Rule::Boolean);
                }
            }
        }
    }

    #[test]
    fn parse_array_empty_success() {
        let Ok(pairs) = ExprParser::parse(Rule::Array, "[]") else {
            panic!("unable to parse empty Array");
        };

        for pair in pairs {
            assert_eq!(pair.as_rule(), Rule::Array);
            assert_eq!(pair.into_inner().count(), 0_usize);
        }
    }

    #[test]
    fn parse_symbol_array_success() {
        let Ok(pairs) = ExprParser::parse(Rule::Symbol, "[1, 2, 3]") else {
            panic!("unable to parse Symbol containing an array");
        };

        for pair in pairs {
            assert_eq!(pair.as_rule(), Rule::Symbol);
            let inner = pair.into_inner().next().unwrap();
            assert_eq!(inner.as_rule(), Rule::Array);
        }
    }

    #[test]
    fn parse_symbol_success() {
        let data = [
            vec!["98"],
            vec!["-98"],
            vec!["0"],
            vec!["156"],
            vec!["-156"],
            vec!["0.945"],
            vec!["-0.945"],
            vec!["140.2341"],
            vec!["-140.2341"],
            vec!["true"],
            vec!["false"],
            vec!["\"hello world\""],
            vec!["customer", "customer"],
            vec!["customer.name", "customer", "name"],
            vec!["customer.123", "customer", "123"],
            vec!["customer.name.to_string", "customer", "name", "to_string"],
            vec![
                "customer.name23_23.length",
                "customer",
                "name23_23",
                "length",
            ],
        ];
        for symbol in data {
            let Ok(pairs) = ExprParser::parse(Rule::Symbol, symbol[0]) else {
                panic!("unable to parse Symbol");
            };
            for pair in pairs {
                let Rule::Symbol = pair.as_rule() else {
                    panic!("parsed value is not a Symbol rule");
                };

                for pair_inner in pair.into_inner() {
                    match pair_inner.as_rule() {
                        Rule::Number | Rule::Boolean | Rule::String => {
                            assert_eq!(pair_inner.as_span().as_str(), symbol[0]);
                        }

                        Rule::Object => {
                            let object_parts = pair_inner.into_inner();
                            for (i, object_part) in object_parts.into_iter().enumerate() {
                                assert_eq!(object_part.as_rule(), Rule::ObjectPart);
                                assert_eq!(object_part.as_span().as_str(), symbol[i + 1]);
                                assert_eq!(object_part.into_inner().count(), 0_usize);
                            }
                        }

                        _ => panic!("inner pair is not of a valid rule"),
                    }
                }
            }
        }
    }

    #[test]
    fn parse_not_symbol_success() {
        let data = [
            ("!true", Rule::Symbol),
            ("! true", Rule::Symbol),
            ("!customer.active", Rule::Symbol),
            ("!customer.flags[0]", Rule::Symbol),
            ("!!true", Rule::NotSymbol),
            ("! ! true", Rule::NotSymbol),
        ];
        for (expr, expected_inner) in data {
            let Ok(pairs) = ExprParser::parse(Rule::NotSymbol, expr) else {
                panic!("unable to parse NotSymbol: {expr}");
            };
            for pair in pairs {
                let Rule::NotSymbol = pair.as_rule() else {
                    panic!("parsed value is not a NotSymbol rule");
                };
                assert_eq!(pair.as_span().as_str(), expr);
                let inner = pair.into_inner().next().unwrap();
                assert_eq!(
                    inner.as_rule(),
                    expected_inner,
                    "unexpected inner rule for: {expr}"
                );
            }
        }
    }

    #[test]
    fn parse_not_expression_success() {
        let data = [
            "${{ !true }}",
            "${{ !(true) }}",
            "${{ !( true ) }}",
            "${{ !(a == b) }}",
            "${{ !(a && b) }}",
            "${{ !(a || b) }}",
            "${{ !(!(a)) }}",
            "${{ !!(a) }}",
            "${{ !a == false }}",
            "${{ a == !b }}",
            "${{ !a != !b }}",
            "${{ !a && b }}",
            "${{ a && !b }}",
            "${{ !a || !b }}",
            "${{ !(a) && b }}",
            "${{ !(a == true) && c }}",
            "${{ (!a) }}",
            "${{ (!(a)) }}",
            "${{ !a && !(b || c) }}",
        ];
        for expr in data {
            let Ok(pairs) = ExprParser::parse(Rule::Full, expr) else {
                panic!("unable to parse Full rule: {expr}");
            };
            for full in pairs {
                for inner in full.into_inner() {
                    let rule = inner.as_rule();
                    assert!(
                        rule == Rule::Expression || rule == Rule::LogicalExpression,
                        "unexpected rule {rule:?} for: {expr}"
                    );
                }
            }
        }
    }

    #[test]
    fn parse_not_expression_failure() {
        let data = [
            "${{ ! }}",
            "${{ !() }}",
            "${{ ! == true }}",
            "${{ a == ! }}",
            "${{ !( }}",
            "${{ !a == }}",
        ];
        for expr in data {
            assert!(
                ExprParser::parse(Rule::Full, expr).is_err(),
                "expected a parse error for: {expr}"
            );
        }
    }

    #[test]
    fn parse_equals_success() {
        let data = [
            "100 == 150.12",
            "100 == -150.12",
            "-100 == -150.12",
            "-100 == 150.12",
            "100== 150.12",
            "100 ==-150.12",
            "-100==-150.12",
            "100 == true",
            "true== true",
            "true ==false",
            "false==false",
            "\"hello\" == 100",
            "\"hello\" == -100",
            "\"hello\" == true",
            "\"hello\" == false",
            "\"hello\" == customer.name.length",
            "\"hello\" == customer.name.length",
            "\"hello\" == customer.name23_23.length",
            "\"hello\" == \"hello world\"",
            "100 == \"hello\"",
            "-100 == \"hello\"",
            "true == \"hello\"",
            "false == \"hello\"",
            "customer.name.length == \"hello\"",
            "\"hello world\" == \"hello\"",
        ];
        for op in data {
            let pair = ExprParser::parse(Rule::Equals, op);
            assert!(pair.is_ok());
        }
    }

    #[test]
    fn parse_not_equals_success() {
        let data = [
            "100 != 150.12",
            "100 != -150.12",
            "-100 != -150.12",
            "-100 != 150.12",
            "100!= 150.12",
            "100 !=-150.12",
            "-100!=-150.12",
            "100 != true",
            "true!= true",
            "true !=false",
            "false!=false",
            "\"hello\" != 100",
            "\"hello\" != -100",
            "\"hello\" != true",
            "\"hello\" != false",
            "\"hello\" != customer.name.length",
            "\"hello\" != customer.name.length",
            "\"hello\" != customer.name23_23.length",
            "\"hello\" != \"hello world\"",
            "100 != \"hello\"",
            "-100 != \"hello\"",
            "true != \"hello\"",
            "false != \"hello\"",
            "customer.name.length != \"hello\"",
            "\"hello world\" != \"hello\"",
        ];
        for op in data {
            let pair = ExprParser::parse(Rule::NotEquals, op);
            assert!(pair.is_ok());
        }
    }

    #[test]
    fn parse_greater_success() {
        let data = [
            "100 > 150.12",
            "100 > -150.12",
            "-100 > -150.12",
            "-100 > 150.12",
            "100> 150.12",
            "100 >-150.12",
            "-100>-150.12",
            "100 > true",
            "true> true",
            "true >false",
            "false>false",
            "\"hello\" > 100",
            "\"hello\" > -100",
            "\"hello\" > true",
            "\"hello\" > false",
            "\"hello\" > customer.name.length",
            "\"hello\" > customer.name.length",
            "\"hello\" > customer.name.length",
            "\"hello\" > customer.name23_23.length",
            "\"hello\" > \"hello world\"",
            "100 > \"hello\"",
            "-100 > \"hello\"",
            "true > \"hello\"",
            "false > \"hello\"",
            "customer.name.length > \"hello\"",
            "\"hello world\" > \"hello\"",
        ];
        for op in data {
            let Ok(pairs) = ExprParser::parse(Rule::Greater, op) else {
                panic!("unable to parse Greater rule");
            };

            for pair in pairs {
                let mut pair_inner = pair.into_inner();

                let Some(left) = pair_inner.next() else {
                    panic!("parsed value doesn't contain a left operand");
                };
                assert_eq!(left.as_rule(), Rule::Symbol);

                let Some(operator) = pair_inner.next() else {
                    panic!("parsed value doesn't contain an operator");
                };
                assert_eq!(operator.as_rule(), Rule::GreaterOperator);

                let Some(right) = pair_inner.next() else {
                    panic!("parsed value doesn't contain a right operand");
                };
                assert_eq!(right.as_rule(), Rule::Symbol);
            }
        }
    }

    #[test]
    fn parse_greater_equals_success() {
        let data = [
            "100 >= 150.12",
            "100 >= -150.12",
            "-100 >= -150.12",
            "-100 >= 150.12",
            "100>= 150.12",
            "100 >=-150.12",
            "-100>=-150.12",
            "100 >= true",
            "true>= true",
            "true >=false",
            "false>=false",
            "\"hello\" >= 100",
            "\"hello\" >= -100",
            "\"hello\" >= true",
            "\"hello\" >= false",
            "\"hello\" >= customer.name.length",
            "\"hello\" >= customer.name.length",
            "\"hello\" >= customer.name.length",
            "\"hello\" >= customer.name23_23.length",
            "\"hello\" >= \"hello world\"",
            "100 >= \"hello\"",
            "-100 >= \"hello\"",
            "true >= \"hello\"",
            "false >= \"hello\"",
            "customer.name.length >= \"hello\"",
            "\"hello world\" >= \"hello\"",
        ];
        for op in data {
            let Ok(pairs) = ExprParser::parse(Rule::GreaterEquals, op) else {
                panic!("unable to parse GreaterEquals rule");
            };

            for pair in pairs {
                let mut pair_inner = pair.into_inner();

                let Some(left) = pair_inner.next() else {
                    panic!("parsed value doesn't contain a left operand");
                };
                assert_eq!(left.as_rule(), Rule::Symbol);

                let Some(operator) = pair_inner.next() else {
                    panic!("parsed value doesn't contain an operator");
                };
                assert_eq!(operator.as_rule(), Rule::GreaterEqualsOperator);

                let Some(right) = pair_inner.next() else {
                    panic!("parsed value doesn't contain a right operand");
                };
                assert_eq!(right.as_rule(), Rule::Symbol);
            }
        }
    }

    #[test]
    fn parse_less_success() {
        let data = [
            "100 < 150.12",
            "100 < -150.12",
            "-100 < -150.12",
            "-100 < 150.12",
            "100< 150.12",
            "100 <-150.12",
            "-100<-150.12",
            "100 < true",
            "true< true",
            "true <false",
            "false<false",
            "\"hello\" < 100",
            "\"hello\" < -100",
            "\"hello\" < true",
            "\"hello\" < false",
            "\"hello\" < customer.name.length",
            "\"hello\" < customer.name.length",
            "\"hello\" < customer.name.length",
            "\"hello\" < customer.name23_23.length",
            "\"hello\" < \"hello world\"",
            "100 < \"hello\"",
            "-100 < \"hello\"",
            "true < \"hello\"",
            "false < \"hello\"",
            "customer.name.length < \"hello\"",
            "\"hello world\" < \"hello\"",
        ];
        for op in data {
            let Ok(pairs) = ExprParser::parse(Rule::Less, op) else {
                panic!("unable to parse Less rule");
            };

            for pair in pairs {
                let mut pair_inner = pair.into_inner();

                let Some(left) = pair_inner.next() else {
                    panic!("parsed value doesn't contain a left operand");
                };
                assert_eq!(left.as_rule(), Rule::Symbol);

                let Some(operator) = pair_inner.next() else {
                    panic!("parsed value doesn't contain an operator");
                };
                assert_eq!(operator.as_rule(), Rule::LessOperator);

                let Some(right) = pair_inner.next() else {
                    panic!("parsed value doesn't contain a right operand");
                };
                assert_eq!(right.as_rule(), Rule::Symbol);
            }
        }
    }

    #[test]
    fn parse_less_equals_success() {
        let data = [
            "100 <= 150.12",
            "100 <= -150.12",
            "-100 <= -150.12",
            "-100 <= 150.12",
            "100<= 150.12",
            "100 <=-150.12",
            "-100<=-150.12",
            "100 <= true",
            "true<= true",
            "true <=false",
            "false<=false",
            "\"hello\" <= 100",
            "\"hello\" <= -100",
            "\"hello\" <= true",
            "\"hello\" <= false",
            "\"hello\" <= customer.name.length",
            "\"hello\" <= customer.name.length",
            "\"hello\" <= customer.name.length",
            "\"hello\" <= customer.name23_23.length",
            "\"hello\" <= \"hello world\"",
            "100 <= \"hello\"",
            "-100 <= \"hello\"",
            "true <= \"hello\"",
            "false <= \"hello\"",
            "customer.name.length <= \"hello\"",
            "\"hello world\" <= \"hello\"",
        ];
        for op in data {
            let Ok(pairs) = ExprParser::parse(Rule::LessEquals, op) else {
                panic!("unable to parse LessEquals rule");
            };

            for pair in pairs {
                let mut pair_inner = pair.into_inner();

                let Some(left) = pair_inner.next() else {
                    panic!("parsed value doesn't contain a left operand");
                };
                assert_eq!(left.as_rule(), Rule::Symbol);

                let Some(operator) = pair_inner.next() else {
                    panic!("parsed value doesn't contain an operator");
                };
                assert_eq!(operator.as_rule(), Rule::LessEqualsOperator);

                let Some(right) = pair_inner.next() else {
                    panic!("parsed value doesn't contain a right operand");
                };
                assert_eq!(right.as_rule(), Rule::Symbol);
            }
        }
    }

    #[test]
    fn parse_logical_and_success() {
        let data = [
            "100 && 150.12",
            "100 && -150.12",
            "-100 && -150.12",
            "-100 && 150.12",
            "100&& 150.12",
            "100 &&-150.12",
            "-100&&-150.12",
            "100 && true",
            "true&& true",
            "true &&false",
            "false&&false",
            "\"hello\" && 100",
            "\"hello\" && -100",
            "\"hello\" && true",
            "\"hello\" && false",
            "\"hello\" && customer.name.length",
            "\"hello\" && customer.name.length",
            "\"hello\" && customer.name.length",
            "\"hello\" && customer.name23_23.length",
            "\"hello\" && \"hello world\"",
            "100 && \"hello\"",
            "-100 && \"hello\"",
            "true && \"hello\"",
            "false && \"hello\"",
            "customer.name.length && \"hello\"",
            "\"hello world\" && \"hello\"",
        ];
        for op in data {
            let Ok(pairs) = ExprParser::parse(Rule::LogicalExpression, op) else {
                panic!("unable to parse LogicalExpression rule");
            };

            for pair in pairs {
                let mut pair_inner = pair.into_inner();

                let Some(and_term) = pair_inner.next() else {
                    panic!("parsed value doesn't contain an and term");
                };
                assert_eq!(and_term.as_rule(), Rule::AndTerm);
                assert!(pair_inner.next().is_none());

                let mut and_term_inner = and_term.into_inner();

                let Some(and_expr) = and_term_inner.next() else {
                    panic!("parsed value doesn't contain an and expression");
                };
                assert_eq!(and_expr.as_rule(), Rule::AndExpression);

                let mut and_expr_inner = and_expr.into_inner();

                let Some(left) = and_expr_inner.next() else {
                    panic!("parsed value doesn't contain a left operand");
                };
                assert_eq!(left.as_rule(), Rule::Expression);

                let Some(operator) = and_expr_inner.next() else {
                    panic!("parsed value doesn't contain an operator");
                };
                assert_eq!(operator.as_rule(), Rule::AndOperator);

                let Some(right) = and_expr_inner.next() else {
                    panic!("parsed value doesn't contain a right operand");
                };
                assert_eq!(right.as_rule(), Rule::Expression);
            }
        }
    }

    #[test]
    fn parse_logical_or_success() {
        let data = [
            "100 || 150.12",
            "100 || -150.12",
            "-100 || -150.12",
            "-100 || 150.12",
            "100|| 150.12",
            "100 ||-150.12",
            "-100||-150.12",
            "100 || true",
            "true|| true",
            "true ||false",
            "false||false",
            "\"hello\" || 100",
            "\"hello\" || -100",
            "\"hello\" || true",
            "\"hello\" || false",
            "\"hello\" || customer.name.length",
            "\"hello\" || customer.name.length",
            "\"hello\" || customer.name.length",
            "\"hello\" || customer.name23_23.length",
            "\"hello\" || \"hello world\"",
            "100 || \"hello\"",
            "-100 || \"hello\"",
            "true || \"hello\"",
            "false || \"hello\"",
            "customer.name.length || \"hello\"",
            "\"hello world\" || \"hello\"",
        ];
        for op in data {
            let Ok(pairs) = ExprParser::parse(Rule::LogicalExpression, op) else {
                panic!("unable to parse LogicalExpression rule");
            };

            for pair in pairs {
                let mut pair_inner = pair.into_inner();

                let Some(left) = pair_inner.next() else {
                    panic!("parsed value doesn't contain a left and term");
                };
                assert_eq!(left.as_rule(), Rule::AndTerm);
                assert_eq!(
                    left.into_inner().next().map(|p| p.as_rule()),
                    Some(Rule::Expression)
                );

                let Some(operator) = pair_inner.next() else {
                    panic!("parsed value doesn't contain an operator");
                };
                assert_eq!(operator.as_rule(), Rule::OrOperator);

                let Some(right) = pair_inner.next() else {
                    panic!("parsed value doesn't contain a right and term");
                };
                assert_eq!(right.as_rule(), Rule::AndTerm);
                assert_eq!(
                    right.into_inner().next().map(|p| p.as_rule()),
                    Some(Rule::Expression)
                );
            }
        }
    }

    fn assert_valid_expression(expr: pest::iterators::Pair<Rule>) {
        assert_eq!(expr.as_rule(), Rule::Expression);
        let expr_inner = expr.into_inner();

        for inner in expr_inner {
            match inner.as_rule() {
                Rule::ExpressionInner => {
                    let mut body = inner.into_inner();
                    assert_eq!(body.len(), 1);

                    let body_inner = body.next().unwrap();
                    assert!(
                        body_inner.as_rule() == Rule::Equals
                            || body_inner.as_rule() == Rule::NotEquals
                            || body_inner.as_rule() == Rule::Greater
                            || body_inner.as_rule() == Rule::GreaterEquals
                            || body_inner.as_rule() == Rule::Less
                            || body_inner.as_rule() == Rule::LessEquals
                            || body_inner.as_rule() == Rule::Symbol
                    );
                }

                // a parenthesized group inside the expression is parsed as a
                // nested logical expression, which is validated separately.
                Rule::LogicalExpression => {}

                _ => panic!(
                    "unexpected rule found inside expression: {:?}",
                    inner.as_rule()
                ),
            }
        }
    }

    #[test]
    fn parse_composite_logical_expression_success() {
        let data = ["100 == 200 && true == false || (\"hello world\" > \"world\") || 100 != 200"];
        for expr in data {
            let Ok(pairs) = ExprParser::parse(Rule::LogicalExpression, expr) else {
                panic!("unable to parse LogicalExpression rule");
            };
            for logical in pairs {
                let logical_inner = logical.into_inner();

                for term in logical_inner {
                    match term.as_rule() {
                        Rule::AndTerm => {
                            let and_term_inner = term.into_inner().next().unwrap();

                            match and_term_inner.as_rule() {
                                Rule::AndExpression => {
                                    for part in and_term_inner.into_inner() {
                                        match part.as_rule() {
                                            Rule::Expression => assert_valid_expression(part),
                                            Rule::AndOperator => {}
                                            _ => panic!("parsed value is not a valid rule"),
                                        }
                                    }
                                }
                                Rule::Expression => assert_valid_expression(and_term_inner),
                                _ => panic!("parsed value is not a valid rule"),
                            }
                        }

                        Rule::OrOperator => {}

                        _ => panic!("parsed value is not a valid rule"),
                    }
                }
            }
        }
    }

    #[test]
    fn parse_expression_with_nested_parens_logical_success() {
        let data = ["(true == true && false == false)"];
        for expr in data {
            let Ok(pairs) = ExprParser::parse(Rule::Expression, expr) else {
                panic!("unable to parse nested parens Expression: {expr}");
            };
            for pair in pairs {
                assert_eq!(pair.as_span().as_str(), expr);
            }
        }
    }

    #[test]
    fn parse_nested_parens_logical_expression_success() {
        let data = [
            "true || (false && false)",
            "(true && false) || true",
            "(true == true) && (false == false)",
            "((true == true) && (false == false)) || 1 == 2",
        ];
        for expr in data {
            let Ok(pairs) = ExprParser::parse(Rule::LogicalExpression, expr) else {
                panic!("unable to parse nested parens LogicalExpression: {expr}");
            };
            for pair in pairs {
                assert_eq!(pair.as_span().as_str(), expr);
            }
        }
    }

    #[test]
    fn parse_full_expression_success() {
        let data = ["${{ 100 == 200 && true == false }}", "${{ 100 == 200 }}"];
        for expr in data {
            let Ok(pairs) = ExprParser::parse(Rule::Full, expr) else {
                panic!("unable to parse Full rule");
            };
            for full in pairs {
                let full_inner = full.into_inner();

                for expr in full_inner {
                    let expr_rule = expr.as_rule();
                    assert!(expr_rule == Rule::Expression || expr_rule == Rule::LogicalExpression);
                }
            }
        }
    }

    #[test]
    fn parse_full_expression_with_text_around_it_failure() {
        let data = [
            "${{ inputs.flag }} == false",
            "x ${{ true }}",
            "${{ true }} x",
            "${{ true }}}",
        ];
        for expr in data {
            assert!(
                ExprParser::parse(Rule::Full, expr).is_err(),
                "expected a parse error for: {expr}"
            );
        }
    }

    #[test]
    fn parse_full_expression_with_dangling_logical_operator_failure() {
        let data = [
            "${{ true && }}",
            "${{ true || }}",
            "${{ && true }}",
            "${{ true && false || }}",
        ];
        for expr in data {
            assert!(
                ExprParser::parse(Rule::Full, expr).is_err(),
                "expected a parse error for: {expr}"
            );
        }
    }
}
