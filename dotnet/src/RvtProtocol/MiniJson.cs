using System;
using System.Collections;
using System.Collections.Generic;
using System.Globalization;
using System.Text;

namespace RvtHarness.Protocol
{
    public static class MiniJson
    {
        public static object? Parse(string json)
        {
            if (json == null) return null;
            var parser = new Parser(json);
            var value = parser.ParseValue();
            parser.SkipWhitespace();
            return value;
        }

        public static Dictionary<string, object?> ParseObject(string json)
        {
            var val = Parse(json);
            if (val is Dictionary<string, object?> dict)
                return dict;
            throw new FormatException("Expected JSON object.");
        }

        public static string Stringify(object? value)
        {
            var sb = new StringBuilder(256);
            WriteValue(sb, value);
            return sb.ToString();
        }

        public static string? GetString(Dictionary<string, object?> obj, string key)
        {
            if (!obj.TryGetValue(key, out var v) || v == null) return null;
            return v as string ?? Convert.ToString(v, CultureInfo.InvariantCulture);
        }

        public static bool GetBool(Dictionary<string, object?> obj, string key, bool defaultValue = false)
        {
            if (!obj.TryGetValue(key, out var v) || v == null) return defaultValue;
            if (v is bool b) return b;
            return bool.TryParse(v.ToString(), out var parsed) ? parsed : defaultValue;
        }

        public static int GetInt(Dictionary<string, object?> obj, string key, int defaultValue = 0)
        {
            if (!obj.TryGetValue(key, out var v) || v == null) return defaultValue;
            if (v is long l) return (int)l;
            if (v is int i) return i;
            if (v is double d) return (int)d;
            return int.TryParse(v.ToString(), NumberStyles.Integer, CultureInfo.InvariantCulture, out var parsed)
                ? parsed
                : defaultValue;
        }

        public static long GetLong(Dictionary<string, object?> obj, string key, long defaultValue = 0)
        {
            if (!obj.TryGetValue(key, out var v) || v == null) return defaultValue;
            if (v is long l) return l;
            if (v is int i) return i;
            if (v is double d) return (long)d;
            return long.TryParse(v.ToString(), NumberStyles.Integer, CultureInfo.InvariantCulture, out var parsed)
                ? parsed
                : defaultValue;
        }

        public static Dictionary<string, object?>? GetObject(Dictionary<string, object?> obj, string key)
        {
            if (!obj.TryGetValue(key, out var v)) return null;
            return v as Dictionary<string, object?>;
        }

        public static List<object?>? GetArray(Dictionary<string, object?> obj, string key)
        {
            if (!obj.TryGetValue(key, out var v)) return null;
            return v as List<object?>;
        }

        public static List<string> GetStringList(Dictionary<string, object?> obj, string key)
        {
            var result = new List<string>();
            var arr = GetArray(obj, key);
            if (arr == null) return result;
            foreach (var item in arr)
            {
                if (item != null)
                    result.Add(item as string ?? Convert.ToString(item, CultureInfo.InvariantCulture) ?? string.Empty);
            }
            return result;
        }

        private static void WriteValue(StringBuilder sb, object? value)
        {
            switch (value)
            {
                case null:
                    sb.Append("null");
                    return;
                case bool b:
                    sb.Append(b ? "true" : "false");
                    return;
                case string s:
                    WriteString(sb, s);
                    return;
                case char c:
                    WriteString(sb, c.ToString());
                    return;
                case byte or sbyte or short or ushort or int or uint or long or ulong:
                    sb.Append(Convert.ToString(value, CultureInfo.InvariantCulture));
                    return;
                case float f:
                    sb.Append(float.IsNaN(f) || float.IsInfinity(f) ? "null" : f.ToString("R", CultureInfo.InvariantCulture));
                    return;
                case double d:
                    sb.Append(double.IsNaN(d) || double.IsInfinity(d) ? "null" : d.ToString("R", CultureInfo.InvariantCulture));
                    return;
                case decimal dec:
                    sb.Append(dec.ToString(CultureInfo.InvariantCulture));
                    return;
                case DateTime dt:
                    WriteString(sb, dt.ToUniversalTime().ToString("O", CultureInfo.InvariantCulture));
                    return;
                case DateTimeOffset dto:
                    WriteString(sb, dto.ToUniversalTime().ToString("O", CultureInfo.InvariantCulture));
                    return;
                case Guid g:
                    WriteString(sb, g.ToString("D"));
                    return;
                case IDictionary dict:
                    sb.Append('{');
                    bool firstObj = true;
                    foreach (DictionaryEntry entry in dict)
                    {
                        if (!firstObj) sb.Append(',');
                        firstObj = false;
                        WriteString(sb, Convert.ToString(entry.Key, CultureInfo.InvariantCulture) ?? string.Empty);
                        sb.Append(':');
                        WriteValue(sb, entry.Value);
                    }
                    sb.Append('}');
                    return;
                case IEnumerable seq:
                    sb.Append('[');
                    bool firstArr = true;
                    foreach (var item in seq)
                    {
                        if (!firstArr) sb.Append(',');
                        firstArr = false;
                        WriteValue(sb, item);
                    }
                    sb.Append(']');
                    return;
                default:
                    var type = value.GetType();
                    if (type.IsEnum)
                    {
                        WriteString(sb, value.ToString() ?? string.Empty);
                        return;
                    }
                    var props = type.GetProperties(System.Reflection.BindingFlags.Public | System.Reflection.BindingFlags.Instance);
                    sb.Append('{');
                    bool firstProp = true;
                    foreach (var p in props)
                    {
                        if (!p.CanRead || p.GetIndexParameters().Length > 0) continue;
                        if (!firstProp) sb.Append(',');
                        firstProp = false;
                        WriteString(sb, p.Name);
                        sb.Append(':');
                        object? pv;
                        try { pv = p.GetValue(value, null); }
                        catch { pv = null; }
                        WriteValue(sb, pv);
                    }
                    sb.Append('}');
                    return;
            }
        }

        private static void WriteString(StringBuilder sb, string s)
        {
            sb.Append('"');
            foreach (var ch in s)
            {
                switch (ch)
                {
                    case '"': sb.Append("\\\""); break;
                    case '\\': sb.Append("\\\\"); break;
                    case '\b': sb.Append("\\b"); break;
                    case '\f': sb.Append("\\f"); break;
                    case '\n': sb.Append("\\n"); break;
                    case '\r': sb.Append("\\r"); break;
                    case '\t': sb.Append("\\t"); break;
                    default:
                        if (ch < 0x20)
                            sb.Append("\\u").Append(((int)ch).ToString("x4", CultureInfo.InvariantCulture));
                        else
                            sb.Append(ch);
                        break;
                }
            }
            sb.Append('"');
        }

        private sealed class Parser
        {
            private readonly string _s;
            private int _pos;

            public Parser(string s)
            {
                _s = s;
                _pos = 0;
            }

            public void SkipWhitespace()
            {
                while (_pos < _s.Length && char.IsWhiteSpace(_s[_pos])) _pos++;
            }

            public object? ParseValue()
            {
                SkipWhitespace();
                if (_pos >= _s.Length) throw new FormatException("Unexpected end of JSON.");
                char ch = _s[_pos];
                return ch switch
                {
                    '{' => ParseObject(),
                    '[' => ParseArray(),
                    '"' => ParseString(),
                    't' => ParseLiteral("true", true),
                    'f' => ParseLiteral("false", false),
                    'n' => ParseLiteral("null", null),
                    '-' or (>= '0' and <= '9') => ParseNumber(),
                    _ => throw new FormatException($"Unexpected char '{ch}' at position {_pos}.")
                };
            }

            private Dictionary<string, object?> ParseObject()
            {
                var dict = new Dictionary<string, object?>(StringComparer.Ordinal);
                _pos++;
                SkipWhitespace();
                if (_pos < _s.Length && _s[_pos] == '}')
                {
                    _pos++;
                    return dict;
                }
                while (true)
                {
                    SkipWhitespace();
                    var key = ParseString();
                    SkipWhitespace();
                    if (_pos >= _s.Length || _s[_pos] != ':')
                        throw new FormatException($"Expected ':' at position {_pos}.");
                    _pos++;
                    dict[key] = ParseValue();
                    SkipWhitespace();
                    if (_pos >= _s.Length) throw new FormatException("Unterminated object.");
                    if (_s[_pos] == '}') { _pos++; break; }
                    if (_s[_pos] != ',') throw new FormatException($"Expected ',' or '}}' at position {_pos}.");
                    _pos++;
                }
                return dict;
            }

            private List<object?> ParseArray()
            {
                var list = new List<object?>();
                _pos++;
                SkipWhitespace();
                if (_pos < _s.Length && _s[_pos] == ']')
                {
                    _pos++;
                    return list;
                }
                while (true)
                {
                    list.Add(ParseValue());
                    SkipWhitespace();
                    if (_pos >= _s.Length) throw new FormatException("Unterminated array.");
                    if (_s[_pos] == ']') { _pos++; break; }
                    if (_s[_pos] != ',') throw new FormatException($"Expected ',' or ']' at position {_pos}.");
                    _pos++;
                }
                return list;
            }

            private string ParseString()
            {
                if (_pos >= _s.Length || _s[_pos] != '"')
                    throw new FormatException($"Expected '\"' at position {_pos}.");
                _pos++;
                var sb = new StringBuilder();
                while (_pos < _s.Length)
                {
                    char ch = _s[_pos++];
                    if (ch == '"') return sb.ToString();
                    if (ch == '\\')
                    {
                        if (_pos >= _s.Length) throw new FormatException("Unterminated escape.");
                        char esc = _s[_pos++];
                        switch (esc)
                        {
                            case '"': sb.Append('"'); break;
                            case '\\': sb.Append('\\'); break;
                            case '/': sb.Append('/'); break;
                            case 'b': sb.Append('\b'); break;
                            case 'f': sb.Append('\f'); break;
                            case 'n': sb.Append('\n'); break;
                            case 'r': sb.Append('\r'); break;
                            case 't': sb.Append('\t'); break;
                            case 'u':
                                if (_pos + 4 > _s.Length) throw new FormatException("Invalid unicode escape.");
                                var hex = _s.Substring(_pos, 4);
                                sb.Append((char)int.Parse(hex, NumberStyles.HexNumber, CultureInfo.InvariantCulture));
                                _pos += 4;
                                break;
                            default:
                                throw new FormatException($"Unknown escape '\\{esc}'.");
                        }
                    }
                    else
                    {
                        sb.Append(ch);
                    }
                }
                throw new FormatException("Unterminated string.");
            }

            private object? ParseLiteral(string literal, object? result)
            {
                if (_pos + literal.Length > _s.Length ||
                    string.CompareOrdinal(_s, _pos, literal, 0, literal.Length) != 0)
                {
                    throw new FormatException($"Expected '{literal}' at position {_pos}.");
                }
                _pos += literal.Length;
                return result;
            }

            private object ParseNumber()
            {
                int start = _pos;
                bool isFloat = false;
                if (_s[_pos] == '-') _pos++;
                while (_pos < _s.Length && char.IsDigit(_s[_pos])) _pos++;
                if (_pos < _s.Length && _s[_pos] == '.')
                {
                    isFloat = true;
                    _pos++;
                    while (_pos < _s.Length && char.IsDigit(_s[_pos])) _pos++;
                }
                if (_pos < _s.Length && (_s[_pos] == 'e' || _s[_pos] == 'E'))
                {
                    isFloat = true;
                    _pos++;
                    if (_pos < _s.Length && (_s[_pos] == '+' || _s[_pos] == '-')) _pos++;
                    while (_pos < _s.Length && char.IsDigit(_s[_pos])) _pos++;
                }
                var numStr = _s.Substring(start, _pos - start);
                if (!isFloat && long.TryParse(numStr, NumberStyles.Integer, CultureInfo.InvariantCulture, out var l))
                    return l;
                return double.Parse(numStr, NumberStyles.Float, CultureInfo.InvariantCulture);
            }
        }
    }
}
