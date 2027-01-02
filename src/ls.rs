// Decoder tolerante do formato LightSpeed (LS) do Messenger web.
// Reimplementação própria em Rust do formato wire público (steps
// [tipo, args...] dentro de payloads JSON publicados via GraphQL):
// É o programa simples que o servidor
// devolve em `payload` + `dependencies`. Este módulo é puro: entra
// Value JSON, sai a lista de chamadas a stored procedures com os
// argumentos já avaliados. Quem aplica as chamadas é messenger.rs.
use serde_json::{json, Map, Value};
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq)]
pub struct LsCall {
    pub name: String,
    pub args: Vec<Value>,
}

/// IDs numéricos de procedures (datascript) -> nome da tabela LS.
/// Subconjunto relevante para threads/mensagens/contactos/participantes.
fn numeric_procedure_name(id: i64) -> Option<&'static str> {
    Some(match id {
        3023504024173126418 => "LSAddParticipantIdToGroupThread",
        3069495610480938632 => "LSDeleteThenInsertMessage",
        2275647257772559518 => "LSDeleteThenInsertThread",
        6463377555038233225 => "LSInsertMessage",
        6453022648990516789 => "LSMarkThreadRead",
        6481229864284224212 => "LSSyncUpdateThreadName",
        5361594616878292729 => "LSUpdateReadReceipt",
        7013937780402676578 => "LSUpsertMessage",
        3359666221412214536 => "LSEditMessage",
        _ => return None,
    })
}

pub fn base64_decode(input: &str) -> Vec<u8> {
    fn val(b: u8) -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some((b - b'A') as u32),
            b'a'..=b'z' => Some((b - b'a' + 26) as u32),
            b'0'..=b'9' => Some((b - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            b'-' => Some(62),
            b'_' => Some(63),
            _ => None,
        }
    }
    let mut out: Vec<u8> = Vec::new();
    let mut acc: u32 = 0;
    let mut nbits: u32 = 0;
    for &b in input.as_bytes() {
        if b == b'=' || b.is_ascii_whitespace() {
            continue;
        }
        let Some(v) = val(b) else { continue };
        acc = (acc << 6) | v;
        nbits += 6;
        if nbits >= 8 {
            nbits -= 8;
            out.push((acc >> nbits) as u8);
        }
    }
    out
}

pub fn num_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else if let Some(u) = n.as_u64() {
                Some(u as i64)
            } else {
                n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)
            }
        }
        Value::String(s) => {
            let t = s.trim();
            t.parse::<i64>()
                .ok()
                .or_else(|| t.parse::<f64>().ok().filter(|f| f.is_finite()).map(|f| f as i64))
        }
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        _ => None,
    }
}

pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => {
            if let Ok(n) = s.trim().parse::<f64>() {
                n != 0.0
            } else {
                !s.is_empty()
            }
        }
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn stringify(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn is_step(v: &Value) -> bool {
    matches!(v, Value::Array(a) if !a.is_empty() && num_i64(&a[0]).is_some() && a[0].is_number())
}

struct Decoder<'a> {
    refs: HashMap<i64, Value>,
    deps: &'a HashMap<String, String>,
    calls: Vec<LsCall>,
}

impl<'a> Decoder<'a> {
    fn eval(&mut self, v: &Value) -> Value {
        let Value::Array(arr) = v else {
            return v.clone();
        };
        if arr.is_empty() || !is_step(v) {
            // Array literal: avalia só os elementos que pareçam steps.
            return Value::Array(
                arr.iter()
                    .map(|e| if is_step(e) { self.eval(e) } else { e.clone() })
                    .collect(),
            );
        }
        let op = num_i64(&arr[0]).unwrap_or(0);
        let args = &arr[1..];
        let ev = |d: &mut Self, a: &Value| d.eval(a);
        match op {
            1 => {
                // BLOCK: itera sub-steps.
                let mut last = Value::Null;
                for a in args {
                    last = ev(self, a);
                }
                last
            }
            2 => {
                // LOAD refs[k]
                let k = args.first().and_then(num_i64).unwrap_or(0);
                self.refs.get(&k).cloned().unwrap_or(Value::Null)
            }
            3 => {
                // STORE refs[k] = eval(arg1)
                if let (Some(k), Some(val)) = (args.first().and_then(num_i64), args.get(1)) {
                    let v = ev(self, val);
                    self.refs.insert(k, v.clone());
                    v
                } else {
                    Value::Null
                }
            }
            4 => {
                // STORE_ARRAY refs[k] = eval(arg1); restantes p/ side-effects.
                if let (Some(k), Some(val)) = (args.first().and_then(num_i64), args.get(1)) {
                    let v = ev(self, val);
                    self.refs.insert(k, v.clone());
                    for a in &args[2..] {
                        ev(self, a);
                    }
                    v
                } else {
                    Value::Null
                }
            }
            5 => {
                // CALL_STORED_PROCEDURE
                if let Some(first) = args.first() {
                    let name = match first {
                        Value::String(s) => self
                            .deps
                            .get(s)
                            .cloned()
                            .unwrap_or_else(|| s.clone()),
                        Value::Number(_) => match num_i64(first) {
                            Some(id) => numeric_procedure_name(id)
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| id.to_string()),
                            None => String::new(),
                        },
                        _ => {
                            let evaluated = ev(self, first);
                            match num_i64(&evaluated) {
                                Some(id) => numeric_procedure_name(id)
                                    .map(|s| s.to_string())
                                    .unwrap_or_else(|| id.to_string()),
                                None => stringify(&evaluated),
                            }
                        }
                    };
                    let call_args: Vec<Value> =
                        args[1..].iter().map(|a| ev(self, a)).collect();
                    if !name.is_empty() {
                        self.calls.push(LsCall { name, args: call_args });
                    }
                }
                Value::Null
            }
            8 => Value::Array(args.iter().map(|a| ev(self, a)).collect()),
            9 => Value::Null,
            12 => args.last().map(|a| ev(self, a)).unwrap_or(Value::Null),
            16 => {
                // TO_BLOB base64 -> bytes (utf8 -> string, senão array de números)
                match args.first().map(|a| ev(self, a)) {
                    Some(Value::String(s)) => {
                        let bytes = base64_decode(&s);
                        match String::from_utf8(bytes.clone()) {
                            Ok(text) => Value::String(text),
                            Err(_) => Value::Array(
                                bytes.iter().map(|b| json!(*b)).collect(),
                            ),
                        }
                    }
                    Some(other) => other,
                    None => Value::Null,
                }
            }
            19 => match args.first().map(|a| ev(self, a)) {
                Some(v) => json!(num_i64(&v).unwrap_or(0)),
                None => json!(0),
            },
            20 => match args.first().map(|a| ev(self, a)) {
                Some(v) => Value::String(num_i64(&v).unwrap_or(0).to_string()),
                None => Value::String("0".into()),
            },
            23 => {
                // IF cond>0 -> branch1 senão branch2 (se existir)
                let cond = args.first().map(|a| ev(self, a)).unwrap_or(Value::Null);
                let positive = num_i64(&cond).map(|n| n > 0).unwrap_or(false);
                if positive {
                    args.get(1).map(|a| ev(self, a)).unwrap_or(Value::Null)
                } else if let Some(b2) = args.get(2) {
                    if b2.is_null() {
                        Value::Null
                    } else {
                        ev(self, b2)
                    }
                } else {
                    Value::Null
                }
            }
            24 => {
                // OR numérico: primeiro truthy, senão o último avaliado
                let mut last = json!(0);
                for a in args {
                    last = ev(self, a);
                    if truthy(&last) {
                        return last;
                    }
                }
                last
            }
            25 => {
                // AND numérico: primeiro falsy, senão o último avaliado
                let mut last = json!(1);
                for a in args {
                    last = ev(self, a);
                    if !truthy(&last) {
                        return last;
                    }
                }
                last
            }
            26 => {
                // NOT: 1 se 0/null/false/vazio senão 0
                let v = args.first().map(|a| ev(self, a)).unwrap_or(Value::Null);
                json!(if truthy(&v) { 0 } else { 1 })
            }
            27 => {
                let v = args.first().map(|a| ev(self, a)).unwrap_or(Value::Null);
                json!(v.is_null())
            }
            28 => args.first().map(|a| ev(self, a)).unwrap_or(Value::Null),
            29..=46 => {
                // Comparações GENERIC/I64/BLOB EQUAL/NOT_EQUAL/GREATER/
                // LESS(_OR_EQUAL): numérico se ambos numéricos, senão strings.
                let mut it = args.iter();
                let l = it.next().map(|a| ev(self, a)).unwrap_or(Value::Null);
                let r = it.next().map(|a| ev(self, a)).unwrap_or(Value::Null);
                let (ln, rn) = (num_i64(&l), num_i64(&r));
                let cmp: std::cmp::Ordering = if let (Some(x), Some(y)) = (ln, rn) {
                    x.cmp(&y)
                } else {
                    stringify(&l).cmp(&stringify(&r))
                };
                use std::cmp::Ordering::*;
                let result = match op {
                    29 | 30 | 31 => cmp == Equal,
                    32 | 33 | 34 => cmp != Equal,
                    35 | 36 | 37 => cmp == Greater,
                    38 | 39 | 40 => cmp == Greater || cmp == Equal,
                    41 | 42 | 43 => cmp == Less,
                    _ => cmp == Less || cmp == Equal,
                };
                json!(result)
            }
            50 => Value::Array(args.iter().map(|a| ev(self, a)).collect()),
            51 => {
                // ARRAY_APPEND(clone do arg0, eval arg1)
                let mut arr = match args.first().map(|a| ev(self, a)) {
                    Some(Value::Array(a)) => a,
                    _ => Vec::new(),
                };
                if let Some(x) = args.get(1) {
                    arr.push(ev(self, x));
                }
                Value::Array(arr)
            }
            52 => {
                let v = args.first().map(|a| ev(self, a)).unwrap_or(Value::Null);
                json!(match &v {
                    Value::Array(a) => a.len() as i64,
                    Value::Object(o) => o.len() as i64,
                    Value::String(s) => s.chars().count() as i64,
                    _ => 0,
                })
            }
            53 => Value::Object(Map::new()),
            54 => {
                let map = args.first().map(|a| ev(self, a)).unwrap_or(Value::Null);
                let key = args.get(1).map(|a| ev(self, a)).unwrap_or(Value::Null);
                map.get(&stringify(&key)).cloned().unwrap_or(Value::Null)
            }
            55 => {
                // MAP_SET: clona o mapa do arg0 e seta chave arg1 = arg2
                let mut map = match args.first().map(|a| ev(self, a)) {
                    Some(Value::Object(o)) => o,
                    _ => Map::new(),
                };
                if let (Some(k), Some(v)) = (args.get(1), args.get(2)) {
                    let key = ev(self, k);
                    let val = ev(self, v);
                    map.insert(stringify(&key), val);
                }
                Value::Object(map)
            }
            59 => {
                // STR_JOIN: concatena stringify dos args
                let mut out = String::new();
                for a in args {
                    out.push_str(&stringify(&ev(self, a)));
                }
                Value::String(out)
            }
            60 => json!(crate::normalize::now_ms()),
            61 => {
                let v = args.first().map(|a| ev(self, a)).unwrap_or(Value::Null);
                Value::String(serde_json::to_string(&v).unwrap_or_default())
            }
            68 | 69 | 70 => {
                if op == 70 {
                    let v = args.first().map(|a| ev(self, a)).unwrap_or(Value::Null);
                    json!(num_i64(&v).unwrap_or(0))
                } else {
                    let mut acc: i64 = 0;
                    for a in args {
                        acc += num_i64(&ev(self, a)).unwrap_or(0);
                    }
                    json!(acc)
                }
            }
            74 => {
                let v = args.first().map(|a| ev(self, a)).unwrap_or(Value::Null);
                Value::String(stringify(&v).trim().to_string())
            }
            75 => {
                // STR_REPLACE(string, from, to)
                let s = stringify(&args.first().map(|a| ev(self, a)).unwrap_or(Value::Null));
                let from = stringify(&args.get(1).map(|a| ev(self, a)).unwrap_or(Value::Null));
                let to = stringify(&args.get(2).map(|a| ev(self, a)).unwrap_or(Value::Null));
                if from.is_empty() {
                    Value::String(s)
                } else {
                    Value::String(s.replace(&from, &to))
                }
            }
            76 => {
                // JOIN: (sep, array) junta com sep; senão concatena args.
                if args.len() == 2 {
                    let first = ev(self, &args[0]);
                    let second = ev(self, &args[1]);
                    if let Value::Array(items) = &second {
                        let sep = stringify(&first);
                        let joined: Vec<String> =
                            items.iter().map(stringify).collect();
                        return Value::String(joined.join(&sep));
                    }
                    return Value::String(format!("{}{}", stringify(&first), stringify(&second)));
                }
                let mut out = String::new();
                for a in args {
                    out.push_str(&stringify(&ev(self, a)));
                }
                Value::String(out)
            }
            78 => {
                let v = args.first().map(|a| ev(self, a)).unwrap_or(Value::Null);
                json!(match &v {
                    Value::String(s) => s.chars().count() as i64,
                    Value::Array(a) => a.len() as i64,
                    Value::Object(o) => o.len() as i64,
                    _ => 0,
                })
            }
            81 | 85 => fold_nums(self, args, |a, b| a.wrapping_sub(b), 0),
            82 | 86 => fold_nums(self, args, |a, b| a.wrapping_mul(b), 1),
            83 | 87 => fold_nums(self, args, |a, b| if b == 0 { 0 } else { a / b }, 0),
            84 | 88 => fold_nums(self, args, |a, b| if b == 0 { 0 } else { a % b }, 0),
            91 => fold_nums(self, args, |a, b| a.wrapping_shl(b.rem_euclid(64) as u32), 0),
            92 | 93 => fold_nums(self, args, |a, b| a.wrapping_shr(b.rem_euclid(64) as u32), 0),
            94 => fold_nums(self, args, |a, b| a & b, -1),
            95 => fold_nums(self, args, |a, b| a | b, 0),
            96 => fold_nums(self, args, |a, b| a ^ b, 0),
            97 => {
                let cond = args.first().map(|a| ev(self, a)).unwrap_or(Value::Null);
                if truthy(&cond) {
                    args.get(1).map(|a| ev(self, a)).unwrap_or(Value::Null)
                } else {
                    args.get(2).map(|a| ev(self, a)).unwrap_or(Value::Null)
                }
            }
            99 => {
                let first = args.first().map(|a| ev(self, a)).unwrap_or(Value::Null);
                if first.is_null() {
                    args.get(1).map(|a| ev(self, a)).unwrap_or(Value::Null)
                } else {
                    first
                }
            }
            _ => {
                // READ_GK/QE/RNG/desconhecidos: avalia filhos-step p/ não
                // perder CALLs aninhados, resultado null.
                for a in args {
                    if is_step(a) {
                        ev(self, a);
                    }
                }
                Value::Null
            }
        }
    }
}

fn fold_nums<F: Fn(i64, i64) -> i64>(d: &mut Decoder, args: &[Value], f: F, init: i64) -> Value {
    let mut it = args.iter();
    let mut acc = match it.next() {
        Some(first) => num_i64(&d.eval(first)).unwrap_or(init),
        None => return json!(init),
    };
    for a in it {
        acc = f(acc, num_i64(&d.eval(a)).unwrap_or(0));
    }
    json!(acc)
}

/// Decodifica um payload LS ({name, step} ou step direto) para chamadas.
pub fn decode_payload(payload: &Value, deps: &HashMap<String, String>) -> Vec<LsCall> {
    let step = match payload {
        Value::Object(o) => match o.get("step") {
            Some(s) => s.clone(),
            None => return Vec::new(),
        },
        Value::Array(_) => payload.clone(),
        _ => return Vec::new(),
    };
    let mut d = Decoder {
        refs: HashMap::new(),
        deps,
        calls: Vec::new(),
    };
    d.eval(&step);
    d.calls
}

fn deps_from_value(v: &Value, out: &mut HashMap<String, String>) {
    match v {
        Value::Array(items) => {
            for item in items {
                deps_from_value(item, out);
            }
        }
        Value::Object(o) => {
            if let Some(name) = o.get("name").and_then(|n| n.as_str()) {
                let dr = o
                    .get("__dr")
                    .or_else(|| o.get("value").and_then(|val| val.get("__dr")))
                    .and_then(|d| d.as_str());
                if let Some(dr) = dr {
                    out.insert(name.to_string(), dr.to_string());
                    return;
                }
            }
            // Forma mapa {nome: "__dr"} ou {nome: {__dr}}.
            for (k, val) in o {
                match val {
                    Value::String(s) => {
                        out.entry(k.clone()).or_insert_with(|| s.clone());
                    }
                    Value::Object(_) => {
                        if let Some(dr) = val.get("__dr").and_then(|d| d.as_str()) {
                            out.insert(k.clone(), dr.to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

/// Tolera as formas de publicação GraphQL: objeto com `payload` string
/// + `dependencies`/`sp` (viewer.lightspeed_web_request, ou qualquer
/// profundidade via walk recursivo). Dissolve deps nome->__dr e decodifica.
pub fn collect_calls_from_graphql(root: &Value) -> Vec<LsCall> {
    fn walk(v: &Value, calls: &mut Vec<LsCall>) {
        match v {
            Value::Object(o) => {
                let has_payload = o.get("payload").is_some();
                if has_payload && (o.contains_key("dependencies") || o.contains_key("sp")) {
                    let mut deps: HashMap<String, String> = HashMap::new();
                    if let Some(d) = o.get("dependencies") {
                        deps_from_value(d, &mut deps);
                    }
                    if let Some(d) = o.get("sp") {
                        deps_from_value(d, &mut deps);
                    }
                    if let Some(p) = o.get("payload") {
                        let parsed: Option<Value> = match p {
                            Value::String(s) => serde_json::from_str(s).ok(),
                            Value::Object(_) | Value::Array(_) => Some(p.clone()),
                            _ => None,
                        };
                        if let Some(parsed) = parsed {
                            calls.extend(decode_payload(&parsed, &deps));
                        }
                    }
                }
                for (_, child) in o {
                    walk(child, calls);
                }
            }
            Value::Array(items) => {
                for item in items {
                    walk(item, calls);
                }
            }
            _ => {}
        }
    }
    let mut calls = Vec::new();
    walk(root, &mut calls);
    calls
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_deps() -> HashMap<String, String> {
        HashMap::new()
    }

    #[test]
    fn block_com_call_thread_e_mensagem() {
        // BLOCK[ CALL LSDeleteThenInsertThread(k=1001...), CALL LSInsertMessage(...) ]
        let thread_args: Vec<Value> = {
            let mut a: Vec<Value> = (0..90).map(|_| json!(null)).collect();
            a[0] = json!(1_790_000_001_000i64); // ts atividade
            a[1] = json!(1_790_000_000_000i64); // watermark
            a[2] = json!("Olá do Messenger");
            a[3] = json!("Ana Martins");
            a[7] = json!(1001);
            a[18] = json!(2002);
            a[89] = json!(1);
            a
        };
        let msg_args: Vec<Value> = {
            let mut a: Vec<Value> = (0..32).map(|_| json!(null)).collect();
            a[0] = json!("Olá do Messenger");
            a[3] = json!(1001);
            a[5] = json!(1_790_000_001_000i64);
            a[8] = json!("m1");
            a[10] = json!(2002);
            a
        };
        let mut call1 = vec![json!(5), json!("LSDeleteThenInsertThread")];
        call1.extend(thread_args);
        let mut call2 = vec![json!(5), json!("LSInsertMessage")];
        call2.extend(msg_args);
        let payload = json!({ "name": "batch", "step": [1, call1, call2] });
        let calls = decode_payload(&payload, &no_deps());
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].name, "LSDeleteThenInsertThread");
        assert_eq!(calls[0].args[7], json!(1001));
        assert_eq!(calls[0].args[3], "Ana Martins");
        assert_eq!(calls[1].name, "LSInsertMessage");
        assert_eq!(calls[1].args[0], "Olá do Messenger");
        assert_eq!(calls[1].args[8], "m1");
    }

    #[test]
    fn store_array_side_effect_e_if_not() {
        // STORE_ARRAY 7 = [8, 42, CALL LSInsertMessage("side")] -> a CALL corre.
        // IF(NOT(0)) -> executa branch1 (call), senão branch2 (outra call).
        let payload = json!({
            "name": "x",
            "step": [1,
                [4, 7, [8, 42], [5, "LSInsertMessage", "side"]],
                [23, [26, 0], [5, "LSInsertMessage", "branch1"], [5, "LSInsertMessage", "branch2"]]
            ]
        });
        let calls = decode_payload(&payload, &no_deps());
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].args[0], "side");
        assert_eq!(calls[1].args[0], "branch1");
    }

    #[test]
    fn to_blob_e_id_numerico() {
        // TO_BLOB("T2z4") = "Olá" utf8 (base64 de "Ol\xc3\xa1"? usa "aGVsbG8=" -> hello)
        let payload = json!({
            "step": [1,
                [5, 6463377555038233225i64, [16, "aGVsbG8="]],
                [5, "LSInsertMessage", [16, "aGVsbG8="]]
            ]
        });
        let calls = decode_payload(&payload, &no_deps());
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].name, "LSInsertMessage");
        assert_eq!(calls[0].args[0], "hello");
        assert_eq!(calls[1].args[0], "hello");
    }

    #[test]
    fn parse_publish_viewer_com_dependencies() {
        let step = json!([1, [5, "refA", "Olá", 1001]]);
        let doc = json!({
            "data": { "viewer": { "lightspeed_web_request": {
                "target": "xyz",
                "payload": step.to_string(),
                "dependencies": [
                    { "name": "refA", "value": { "__dr": "LSInsertMessage" } }
                ]
            } } }
        });
        // payload string é o {name,step} serializado; aqui step direto serializado também vale.
        let calls = collect_calls_from_graphql(&doc);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "LSInsertMessage");
        assert_eq!(calls[0].args[0], "Olá");
    }

    #[test]
    fn helpers_puros() {
        assert_eq!(num_i64(&json!("42")), Some(42));
        assert_eq!(num_i64(&json!(-3)), Some(-3));
        assert_eq!(num_i64(&json!("abc")), None);
        assert!(truthy(&json!(1)));
        assert!(!truthy(&json!(0)));
        assert!(!truthy(&Value::Null));
        assert!(!truthy(&json!("")));
        assert_eq!(base64_decode("aGVsbG8="), b"hello".to_vec());
    }
}
