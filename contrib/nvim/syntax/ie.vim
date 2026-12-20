" Vim syntax file for the interpolation-engine (.ie) language.
" Language: interpolation-engine
" Maintainer: (local)
"
" Hand-rolled, deliberately simple.
"
" The language has four value types: strings, lists, objects and typed blobs.
" There are no number or boolean types -- `foo = bar` stores the literal string
" "bar", and `8` / `true` are likewise just strings. So every bare *value* is
" highlighted like a quoted string.
"
" Names are letters, digits, `_` and `.` (not starting with a digit): `.` is an ordinary letter,
" so `a.b`, `1.2` and `my/path.file` are single names / values.
"
" Three roles are distinguished:
"   * names   (assignment targets, named-proc read/write annotations) -> Normal
"   * keys    (named-function arguments, object keys: `key = ...`)     -> Label
"   * values  (everything else bare, plus quoted strings)             -> String
" Interpolations `{x}` are coloured distinctly from a bare value `x`.

if exists("b:current_syntax")
  finish
endif

" --- Bare value: any unquoted token, coloured like a string (lowest priority).
" --- interpolation-engine parses a bare value as a string literal that runs until
" --- whitespace or a structural/operator character (`,()[]{}&|=:'"!*+\`). The highlight
" --- mirrors that, so every other character is part of the string -- including `.`, `#`, `/`,
" --- `@`, `~`, digits, etc. So `1.2`, `#ffffff`, `##42af##`, and `a/b@c` are all strings.
" --- `/` is the pattern delimiter here, freeing `"` to appear literally in the class.
syn match ieValue /[^ \t,()[\]{}&|=:'"!*+\\]\+/

" --- Wildcards: `*` and `**` capture, `+` and `++` match without capturing.
syn match ieWildcard "\*\*\=\|++\="

" --- `\` escapes the next character: `\n \t \r \\ \' \" \{ \} \* \+ \~`. Any other escape is
" --- a load error, shown as one.
syn match ieEscape "\\[ntr\\'"{}*+~]"
syn match ieBadEscape "\\[^ntr\\'"{}*+~]"

" --- `{x}...` spreads a list's elements or an object's entries into a pattern.
syn match ieSpread "\%(}\)\@<=\.\.\.\ze\%([ \t,)\]]\|$\)"

" --- `> value` prints (at the start of a statement); `<` followed by a space or quote asks for input.
syn match iePrint "^\s*\zs>"
syn match ieInput "<\ze[ \t'\"]"

" --- Pattern negation `!` before a pattern term.
syn match iePatternNot "!\ze[(\['"{*+~A-Za-z0-9_.]"

" --- `~` matches an UNDEFINED subject (a lookup that resolved to nothing). It is only special in
" --- pattern position -- before a rule's `:` or an `|` alternative -- since `~` is an ordinary
" --- character inside a bare value (`a~b`). Defined after ieValue so it wins at the same position.
syn match ieUndefined "\%(^\|[ \t(|]\)\@<=\~\ze\s*[:|]"

" --- `name(` is a call (built-ins below override this). A name is only a call with its `(`: the same
" --- word elsewhere (`speak = …`, `{speak}`) is a name or a value.
syn match ieFunctionCall "\%(^\|[^A-Za-z0-9_.]\)\@<=[A-Za-z_.][A-Za-z0-9_.]*\ze\s*("

" --- Statement-level assignment / annotation targets: `foo = `, `foo[k] = ` or `foo,bar = `.
" --- These are names, not values, so they stay Normal. (Inside `(...)` the same
" --- `name =` is a keyword argument, handled as ieArgKey within ieArgList.)
syn match ieAssign "[A-Za-z_.][A-Za-z0-9_.]*\%(\[[^\]]*\]\)*\%(\s*,\s*[A-Za-z_.][A-Za-z0-9_.]*\)*\ze\s*="

" --- Inside a `(...)` list: keys (`name =`) vs. positional names (`name` ,/) ).
syn match ieArgKey  "[A-Za-z_.][A-Za-z0-9_.*]*\ze\s*=" contained
syn match ieArgName "\%([(,]\s*\)\@<=[A-Za-z_.][A-Za-z0-9_.]*\ze\s*[,)]" contained

" --- Keywords, meta declarations, and built-in commands -- each only in the position that makes it
" --- one, since any of these words is also an ordinary name or value (`speak = true`, `{loop}`):
" --- `define` before a function name, `loop`/`atom` before a proc's `{`, the rest (`return`
" --- among them) before `(`.
let s:word = '\%(^\|[^A-Za-z0-9_.]\)\@<='
exe 'syn match ieKeyword "' . s:word . 'define\ze\s\+[A-Za-z_.]"'
exe 'syn match ieKeyword "' . s:word . '\%(loop\|atom\)\ze\s*{"'
exe 'syn match ieKeyword "' . s:word . '\%(goto\|label\|return\)\ze\s*("'
exe 'syn match ieMeta "' . s:word . '\%(generation_args\|save_states\)\ze\s*("'
exe 'syn match ieBuiltin "' . s:word . '\%(print\|clear\|sleep\|unescape\|shell\|open\|chat\|write\|show_inserts'
      \ . '\|user_input\|user_choice\|user_edit\|await_insert\|await_empty'
      \ . '\|list_append\|list_concat\|list_slice\|list_index\|list_remove\|list_join'
      \ . '\|text_split\|length\|strip\|speak\|random_choice\|shuffle\|range\|delete\|delete_except'
      \ . '\)\ze\s*("'

" --- Match `?`, and replace `@` (once) / `@@` (until stable), each followed by `(` or whitespace.
" --- `@` is an ordinary character in a bare value (`a@b.c`), so ieReplace is defined after ieValue
" --- to win where it is an operator.
syn match ieMatch   "?\ze[( \t]"
syn match ieReplace "\%(^\|[ \t)\]}'"=]\)\@<=@@\=\ze[( \t]"

" --- Operators.
syn match ieOperator "[=&|:]"

" --- Interpolation `{...}`. The body is a key *expression*, not just a name: it can nest further
" --- interpolations to build the key (`{{2}_list}`), and it can call a command whose arguments are
" --- themselves strings containing interpolations
" --- (`{random_choice(list='{{2}_list}')}`). So the region carries the same contents an argument
" --- list does, and the `}` that closes it is the depth-matched one -- a `}` inside a nested string
" --- or argument list belongs to that nested region, not to this one.
" ---
" --- Two entry forms, because the brace is ambiguous only OUTSIDE a string:
" ---   * bare/statement context -- `{` followed by whitespace, `}` or EOL opens a PROC
" ---     (parser.rs `is_proc_start`), so an interpolation needs some other character next.
" ---   * inside a string -- procs do not exist there, so interp.rs treats every unescaped `{` as an
" ---     interpolation and matches braces by depth. `ieInterpNested` is that unrestricted form; it
" ---     is what strings and interpolation bodies contain.
" ---
" --- `{{` is ambiguous in bare context and needs the second start pattern below. All three of these
" --- occur in real programs:
" ---   `{{ foo bar }}`            nested procs        -- inner `{` takes whitespace, so: proc
" ---   `loop{{tool_calls} ?(…)}`  proc + interpolation -- whitespace before the outer `}`, so: proc
" ---   `{{un}-{defined}}`         ONE interpolation, key computed -- no whitespace at all: interp
" --- The parser decides this by depth-matching the outer brace and rejecting any top-level
" --- whitespace (`brace_encloses_key_expression`). A regex cannot count braces, but requiring two
" --- `}`-terminated runs of non-whitespace is an exact stand-in for the shapes that actually occur.
syn cluster ieInterpBody contains=ieInterpNested,ieEscape,ieBadEscape,ieFunctionCall,ieBuiltin,ieArgList,ieString
syn region ieInterpNested matchgroup=ieInterpDelim start="{" end="}" contained
      \ contains=@ieInterpBody
syn region ieInterp matchgroup=ieInterpDelim
      \ start="{\ze[^ \t{}]"
      \ start="{\ze{\S\{-}}\S\{-}}"
      \ end="}"
      \ contains=@ieInterpBody

" --- List literals `[ ... ]`. Elements are values; no key/name roles inside.
syn region ieList matchgroup=ieListDelim start="\[" end="\]"
      \ contains=ieInput,ieSpread,ieReplace,ieMatch,ieCases,ieValue,ieWildcard,ieEscape,ieBadEscape,iePatternNot,ieFunctionCall,ieBuiltin,ieString,ieInterp,ieList,ieArgList,ieOperator,ieComment,ieMath

" --- Call / object argument lists `( ... )`. Distinguishes keys from positional
" --- names; values fall through to ieValue / ieString / ieInterp.
syn region ieArgList matchgroup=ieDelim start="(" end=")"
      \ contains=ieInput,ieSpread,ieReplace,ieMatch,ieCases,ieArgKey,ieArgName,ieValue,ieWildcard,ieEscape,ieBadEscape,iePatternNot,ieFunctionCall,ieBuiltin,ieString,ieInterp,ieList,ieArgList,ieOperator,ieComment,ieMath

" --- The `( … )` right after `?`, `@` or `@@` holds patterns and cases, where a lone name is a value
" --- (`?(defer)`), not a positional input. Defined after ieArgList so it wins at that `(`.
syn region ieCases matchgroup=ieDelim start="\%([?@]\)\@<=(" end=")"
      \ contains=ieInput,ieSpread,ieReplace,ieMatch,ieCases,ieArgKey,ieValue,ieWildcard,ieEscape,ieBadEscape,iePatternNot,ieFunctionCall,ieBuiltin,ieString,ieInterp,ieList,ieArgList,ieOperator,ieComment,ieMath

" --- Math `#( … )`: its body is math, not .ie values. Numbers, operators, the functions and
" --- constants of src/math.rs, `{…}` operands, and nested parentheses. Defined after ieValue, whose
" --- characters include `#`, so it wins at `#(`; `#FFAA00` stays a value.
syn match  ieMathNumber   "\%(\d\+\.\=\d*\|\.\d\+\)" contained
syn match  ieMathOperator "[-+*/%^]\|[<>]=\=\|==" contained
" --- A bare name (a list key); the functions and constants below take priority, being defined later.
syn match  ieMathName     "\<[A-Za-z_.][A-Za-z0-9_.]*" contained
syn match  ieMathFunction "\<\%(abs\|ceil\|clamp\|exp\|floor\|length\|log\|max\|mean\|min\|rand\|randint\|randn\|round\|sign\|sum\|trunc\)\ze\s*(" contained
syn keyword ieMathConstant pi e contained
syn region ieMathParen matchgroup=ieMathDelim start="(" end=")" contained
      \ contains=ieMathParen,ieMathNumber,ieMathOperator,ieMathFunction,ieMathConstant,ieMathName,ieInterpNested
syn region ieMath matchgroup=ieMathDelim start="#(" end=")"
      \ contains=ieMathParen,ieMathNumber,ieMathOperator,ieMathFunction,ieMathConstant,ieMathName,ieInterpNested

" --- Strings: single and double are one-liners; triple-quoted (""") is multi-line and, inside it,
" --- a lone `"` needs no escaping. Vim gives the LAST-defined item priority when several match at
" --- the same position, so the triple region must come AFTER the double one — otherwise at `"""`
" --- the double region wins, treating the opening quotes as an empty string + a new string and
" --- breaking the highlight. Once the triple region is active a `"` is just region content.
syn region ieString start=+'+ skip=+\\.+ end=+'+ contains=ieInterpNested,ieEscape,ieBadEscape
syn region ieString start=+"+ skip=+\\.+ end=+"+ contains=ieInterpNested,ieEscape,ieBadEscape
syn region ieString start=+"""+ skip=+\\.+ end=+"""+ keepend contains=ieInterpNested,ieEscape,ieBadEscape,@Spell

" --- Comments: `..` to end of line, at the start of a line or after whitespace (save.rs
" --- `starts_comment_at`); elsewhere a `.` is a letter, so `a..b` is a value.
syn match ieComment "\%(^\|\s\)\@<=\.\..*$" contains=@Spell

highlight default link ieValue        String
highlight default link ieString       String
highlight default link ieAssign       Normal
highlight default link ieArgName      Normal
highlight default link ieArgKey       Label
highlight default link ieInterp       Identifier
highlight default link ieInterpDelim  Special
highlight default link ieEscape       SpecialChar
highlight default link ieBadEscape    Error
highlight default link iePatternNot   Operator
highlight default link ieSpread       Operator
highlight default link iePrint        Function
highlight default link ieInput        Function
highlight default link ieComment      Comment
highlight default link ieKeyword      Keyword
highlight default link ieMeta         PreProc
highlight default link ieBuiltin      Function
highlight default link ieFunctionCall Function
highlight default link ieMatch        Conditional
highlight default link ieReplace      Macro
highlight default link ieMathDelim    Macro
highlight default link ieMathNumber   Number
highlight default link ieMathOperator Operator
highlight default link ieMathFunction Function
highlight default link ieMathConstant Constant
highlight default link ieMathName     Identifier
highlight default link ieOperator     Operator
highlight default link ieWildcard     Special
highlight default link ieUndefined    Special
highlight default link ieListDelim    Delimiter
highlight default link ieDelim        Delimiter

" --- Several regions here span lines: `"""` strings, and `(...)` / `[...]` written across
" --- multiple lines. Vim's default is to work out the syntax state from the first visible line,
" --- so a window opened partway down a file (a jump, Ctrl-F, reopening at a saved position)
" --- can't see an earlier opening `"""` -- it reads the closing one as an opening one and
" --- highlights the rest of the buffer as a string. Parsing from line 1 is exact, and at the
" --- size .ie files run the cost isn't noticeable.
syntax sync fromstart

let b:current_syntax = "ie"
