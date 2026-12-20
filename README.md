## Interpolation Engine

Interpolation-Engine is a CLI tool for executing interpolation-language programs. Interpolation-Language is a domain specific language for making programs with string interpolation.

## Development

This started as hand-written Python. The implementation is now entirely vibe-coded Rust.
Syntax highlighting for interpolation-language in vim/nvim is provided at `contrib/nvim/syntax/ie.vim`.

## Usage

Simply execute your program like with any other interpreted language.

```bash
interpolation-engine my_program.ie
```
I prefer the file extension .ie for interpolation-language. Run `interpolation-engine --help` to see all the CLI options.

During a program's execution you can always press `escape` to toggle the main menu. Opening the menu stops program execution; closing the menu resumes it. The main menu offers the following options

1. Save State
2. Load State
3. Reload and Restart
4. Status
5. Quit

Saving and loading states allows you to store and resume execution at any time. The status option shows you stats related to LLM inference, such as generation speeds and KV-cache usage, if your inference endpoint supports it.

If you are ever asked to enter text in an interpolation-engine program, you can press `Shift+Enter` to insert linebreaks and `Enter` to submit your input. Like in most shells, Up/Down cycles through your input history (only remembers inputs from the active session, unless you specified a --history file). You can also press `Ctrl+R` to search history, press it again to jump to earlier matches, `Ctrl+Shift+R` to move to later matches.

## Syntax & Philosophy

A program can be as simple as

```ie
> "Hello, World!"
```
`>` is syntactic sugar for the `print` command. There are dozens of built-in commands, all of them are listed in this file. Of course you can also define user functions. When calling a function, the arguments are always order-independent keyword-arguments. If an argument has a default value, it is optional. Here is another example.
```ie

.. This is how you write comments.
name = Tom
> "Greetings, {name}!"

```

Notice the lack of quotes around `Tom`? You only need to quote strings that contain whitespace. In turn, any whitespace can be used as a delimiter.
Interpolation-language has three data types: strings, lists, and objects (like a dict in python), and a fourth data type called a [blob](#types).

Some commands have return values.

```ie
name = user_input(prompt = 'Name? ')
```

Use `+` to discard return values.

```ie
+ = user_choice(list = [Continue])
```

Expressions are separated by whitespace. These are three valid expressions:

```ie
a = one b = two
c = three
```

Objects use parentheses and preserve order:

```ie
person = (name = Ada species = human)
```

Lists use brackets:

```ie
numbers = [
    1
    2
    3
]
```

Comments start with `..` outside strings, at the start of a line or after whitespace. If a key begins with `..`, quote it.

Single and double quotes are both valid string delimiters, but they must match. Triple-quoted strings are dedented:

```ie
print(text = """
    Good day!
    I have great news for you.
""")
```

In `foo = bar`, `foo` is called an insert key and `bar` is called an insert value. In interpolation-language all strings can be interpolated, even if they are insert keys. You can nest interpolations. They are resolved from the inside out. Can you figure out what might be happening here?

```ie
answer = user_input(prompt = '{question-{i}}')
```

Escape literal braces with `\{` and `\}`. Escaping quotes, writing newlines, tabs and other special characters using '\' works like in other languages.

The `unescape` command un-escapes braces and realizes the interpolations an item contains.

Use `{name[index]}` and `{name[from:to]}` to index and slice. Indices are 1-based. Slices are left- and right-inclusive. Negative indices count from the end, so `-1` is the last item.

```ie
last = {numbers[-1]}
middle = {numbers[2:3]}
```

You can also assign to an index/key.

```ie
person = (name = John id = 9)
numbers = [100,101,102]
person[age] = 26       .. add a key
person[name] = Tom     .. overwrite a key
person[id] = ~         .. remove a key
numbers[-1] = ~        .. remove the last item, later items shift down
```

The equal sign in interpolation-language should not be read as an assignment in the traditional sense. Rather it tells the right-hand expression to store its outputs in the insert key indicated by the left hand side. `foo = bar(...)` means that the procedure `bar()` has write-access to `foo`, and it may write to `foo` for as long as `bar()` is running. Example: `chat` sets `n_outputs_done` to 0 when it starts and to the running count as each output finishes, so a parallel branch can read the count while the reply is still generating. Interpolation-Engine has powerful semantics for parallel branches to interact.

There are two convenient exceptions to the interpolation-language syntax. `save_states(...)` and `generation_args(...)`.
`save_states` is where the current state gets saved when you select `Save State` in the main menu; it gets interpolated right in the program! It is conventionally the last line of the program and will be added if none exists.`generation_args` sets `chat` and `speak` arguments globally (model, sampling, a shared `system`, …); see [`chat`](#chat). It is conventionally the first line, and may appear up to one time.

## Special Interpolation Keys

Most insert keys are set during the runtime, like `name = John`, but there are certain keys that are available even if you have not set them. Using the command line argument `--inserts-dir`, you can specify a directory containing files as possible insert keys. Each text file name becomes a key you can interpolate and more complicated objects such as lists and objects can be stored as an `{insertkey}.ie`file within the directory set with `--inserts-dir`.

There are also the following special keys available.
- `HH:MM`: current local time as hours and minutes.
- `HH:MM:SS`: current local time with seconds.
- `ARG1`, `ARG2`, `ARG{n}`: command-line arguments passed after the program path.
- Style keys (`{RED}`, `{BOLD}`, `{RESET}`, `{#FFAA00}`, …): see [Style keys](#style-keys).

### Style keys

Interpolation-Engine strings are rich and can contain color and style markers. They are set by interpolating the special style keys. E.g. `> '{RED}Hi!'` will print a red `Hi!`, if your terminal supports it. You can also specify arbitrary colors as hex values: `#RRGGBB`/`#RGB`. The hex code must be upper-case too. `{RESET}` clears formatting.

```ie
foo = "This is {BOLD}{RED}very{RESET} important. Pay {#FFAA00}attention{RESET}."
```

- Colors: `BLACK RED GREEN YELLOW BLUE MAGENTA CYAN WHITE GRAY` (16-color SGR, so they follow the terminal theme), or an upper-case hex code `{#FFAA00}` (truecolor).
- Attributes: `BOLD DIM ITALIC UNDERLINE BLINK REVERSE STRIKE` (as supported by the terminal).
- `RESET`: clears all styling back to the default.

A style key is evaluated only when printed, so it survives save/reload and menu redraws. An implicit `{RESET}` is appended to the end of every printed string.

Because the OpenAI API has no rich text, style keys are stripped from anything sent to `chat`.

## Procs, Parallelism & Scopes

Procs are code-blocks, they are defined using `{` and `}`. To differentiate them from interpolations, the opening brace has to be followed by whitespace.

```ie
{ print(text = 'block\n') } & { print(text = 'runs in parallel\n') }
```

`a & b` runs branches in parallel and waits for both. `a | b` only waits for the first one to finish.

A bare proc uses the same scope as its surroundings, but you can define a scoped proc with the following syntax.
```ie
foo bar = (baz qux){
    .. Code
}
```
The code in the proc is assigned the read-rights to `baz` and `qux`, and the write-rights to `foo` and `bar`. Let us look at a concrete example to figure out what is going on.
```ie
.. Outer scope
name = John
gender = man
age = 20
nice_message = (name gender){
    .. Inner scope
    nice_message = "{name} is a nice {gender}." 
    mean_message = "{name} is a rude {gender}!" 
}
```
- `name` & `gender`: Defined in outer scope, can be used in inner scope.
- `age`: Defined in outer scope, can not be used in inner scope.
- `nice_message`: Defined in outer scope from within the proc. Will persist after proc finishes.
- `mean_message`: Only defined in inner scope. Not available outside of proc.

The general form is `writes = (reads){ ... }`: both sides are key lists (`qux bar = (foo bar){ ... }`), and either may be empty (`+ = (foo){ ... }` reads `foo`, commits nothing).

A proc can have the annotations `loop` or `atom`. `loop` turns the proc into an endless loop.
```ie
loop{
    .. Clock program:
    clear()
    print(text="{HH:MM}")
    sleep(seconds=1)
}
```
`atom` makes the proc _atomic_, every read and write operation is performed or aborted together.

You can define named procs, that can be called from anywhere in the program. They look similar to functions but instead of arguments and a return value they have interpolation keys with read-access and interpolation-keys with write-access.

```ie
.. define 
time_label = update_time_label() loop{
    time_label = "It is now {HH:MM}."
    sleep(seconds=1)
}

.. call the named proc from somewhere else
time_label = update_time_label()
```

## `return` & Functions

Functions work similar to other programming languages, they take keyword arguments with optional defaults and can return a value with `return(...)`.

```ie
define shout(text suffix = '!') atom{
    return('{text}{suffix}')
}

message = shout(text = {greeting})
print(text = '{shout(text = {message}, suffix = "!!")}\n')
```

`return` does not terminate the proc. It only sets the return value. You can set it multiple times, and a proc that reads the returned value in parallel will see it update.

```ie
define fetch_all(urls) {
    return((status=starting urls=[]))
    ..
    return((status=done urls={urls}))
}

```

Any proc can return a value, not just functions.
```ie
foo = {
    number = random_choice(list=range(from=1 to=1000))
    return("Your number is {number}.")
}
```

Function arguments are always passed by value. A function/proc can either have no return value, or a return value. What is not allowed is for only some branches to have return values. This is so that static analysis can prevent undefined insert key errors.

You can call functions from within interpolations, or by themselves.

``` ie
> "You rolled a {roll_dice()}!"
player_name = ask_name()
```
Here the parentheses let interpolation-engine know that ask_name is a function name. To assign the string "ask_name()" use quotes.

Destructuring assignment is supported. Here we introduce the wildcard characters `+` and `++`. `+` means "match any item" and, within lists and objects `++` means match any sub-list/sub-object.
```ie
[ first second ] = [1 2]
( name=john_name ++ ) = (age=30 name=John gender=male) .. Extract the value of the key 'name' and store it as 'john_name'.
[ first_person ++ ] = [Abby Betty Charlie] .. ++ spans (and discards) any number of elements
[ ++ last ] = {items}  .. take the last item and assign it to 'last'.
[ + second ++ ] = [1 2] 
( reply = ( content = foo ++) ++) = {returns_nested_structure()}      .. nesting is allowed, here the variable foo is written with the extracted value.
```


## Types

There are four kinds of values: strings, lists and objects plus blobs, which you only ever get from `open`.

- Numbers and booleans are just strings. `41`, `3.14`, and `true` are text. The commands that actually do arithmetic (`#(...)`, `list_index`, `sleep`, ...) parse the number out of the string when they need it.

- Objects map string keys to values. Syntax: `info = ( name = Ayn  age = 20)`. Many commands, e.g. `chat` and `shell` return objects. Interpolation-Language supports normal indexing `{info[name]}` and destructuring. `(name = foo ++) = {info}` is equivalent to `foo = {info[name]}`.

- Blobs have types of their own `open` determines the mime type of the opened file and keeps that information. A command may accept blobs of the type `text` or `image`, but reject `audio`. Commands should only discriminate based on types of information, not the concrete implementation, as such there should be no command that rejects `image/jpg` but accepts `image/png`.

- Strings can contain blobs: A string in interpolation-language is more than a list of Unicode characters. `blob = open(uri = "myfile") print(text="This is my blob: {blob})"` is perfectly valid syntax. If `blob` happens to be text, then it is immediately interpolated like any normal string. If it is a binary blob, however, the blob is embedded in the string. The string still supports all normal string operations such as `text_split` and further interpolation, but it will carry the blob information. How the blob is treated by commands that receive the text depends on the blob mime type and the command. If the blob is an image, then `print` will show the image to the user using the [terminal graphics protocol](https://sw.kovidgoyal.net/kitty/graphics-protocol/), `chat` will pass the image to the LLM (respecting the images position in the text using the OpenAI API for multi-modal inputs, and `#(...)` will raise an error, since it requires a pure text input.

- When a string consists only of a single interpolation, the resulting type is maintained. Without this any interpolation, meaning any access of insert keys would flatten objects and lists to strings.

```ie
foo = "{mylist}" .. the entire string is the interpolation => foo is a list
bar = "{mylist} is cool" .. => bar is a string containing the string representation of mylist.
```

- Interpolation-Engine should have the best static analysis possible. The use case for Interpolation-Engine is building applications or games involving LLM inference. This is inherently unpredictable and each program may run for a long time with repeated user-interactions. It is very frustrating when such a program crashes. Therefore the analyzer proves that, for every path leading to an interpolation, that interpolation key is not just assigned but of the correct type. Each command has a clearly defined list of types it can accept for each argument, and a list of types it can return. (Almost all commands only return a single type.) Interpolation-Language was designed such that we could provide strong guarantees at compile-time (well, Interpolation-Language is interpreted, not compiled).

## Match Syntax

Control flow is implemented with pattern matching.

The three basic syntaxes are
- `input ?( case_1: { proc } case_2: { proc } ...)`: _If this matches, then do this._
- `output = input @( case_1: value_1 case_2: value_2 ...)`: _If this matches, then return this._
- `output = input @@( case_1: value_1 case_2: value_2 ...)`: _If this matches, change it to this and keep going until it does not change any more._

The first branch that matches is executed. `+` matches anything, and `++` matches any sub-list or sub-object. You can also use `*` and `**` which also match anything, except that they capture what they match, allowing you to interpolate it within the case proc.

```ie
{answer} ?(
    yes: > accepted
    no: > rejected
    *: > 'unknown input "{1}"'
)
```

If no case matches, that is an error. It makes incorrect behavior obvious and is always circumventable with a catch-all case (+).

The syntax `{foo} ?({bar}) baz()` is syntax sugar for
```ie
{foo} ?(
    {bar}: baz()
    +: { } .. do nothing
)
```

In words, the `(input) ?( (case) ) (proc)` pattern allows you to write `if` statements.

In an analogous manner, the syntax `out = {foo} @({bar}) {baz}` is syntax sugar for
```ie
out = {foo} @(
    {bar}: {baz}
    *: {1} .. do nothing
)
```

All forms of `@(` and `@@(` support the shorthand notation
```ie
foo =@ ( *green*:{1}blue{2} )
```
Which sets `{foo}` as the input and `foo` as the output name.

Matching works great with nested structures. Use `*` to abstract away anything you don't want to name, not just strings.
Every `*` defines a capture. They are numbered as `{1}`, `{2}`, ... left to right in the order the `*` are written. So `( b = *, a = * )` binds `{1}` from `b` and `{2}` from `a`. You can also use captures within the match itself. This is called backreferencing. E.g. `is_same = [{foo} {bar}] @( [* {1}]: yes  +: no )` Here {1} refers to the `*` in the same capture.
A backreference must point at an *earlier* `*`; interpolation captures (backreference or no) with no matching `*` results in an error before the program runs.

Captures only live inside their branch and disappear afterward. Each capturing construct — `?`, `@` and `@@` — is its own capture scope: inside it, `{1}`, `{2}`, … are the captures *it* binds, and an enclosing construct's captures are cleared (not kept at higher indices), then restored when it finishes. So a `{3}` inside an inner match that binds only `{1}`, `{2}` is a validation error. Non-capturing nesting — a bare `{ }` proc — still sees the enclosing captures; only entering another `?`, `@` or `@@` resets them. To carry an outer capture into an inner one, bind it to a name first (`id = {2}`) and use `{id}`.

Patterns can be combined with `|` (or), `&` (and) and `!` (not). Use parentheses to group them.

```ie
{answer} ?(yes | y | sure) > accepted

[{i} #({i} % 3) #({i} % 5)] ?(
    [+ 0 0]: > FizzBuzz
    [+ 0 +]: > Fizz
    [+ + 0]: > Buzz
    [* + +]: > {1}
)

{p} ?(!(gender = + ++)) p[gender] = unknown  .. set gender if p has none
```

Captures are counted across the whole pattern. Since a capture must never end up undefined, only `+` and `++` are allowed inside `|` and `!`.

```ie
'yellow : blue :: dark : light' ?(
    '* : * :: * : *' & '* :: *': > '{1} {2} {3} {4} {5} {6}'
)
.. yellow blue dark light yellow : blue dark : light
```

Text that is interpolated into a pattern is matched literally, so a `*` in an insert value is not a wildcard. To write a literal `*`, `+` or `~` in a pattern, escape it: `\*`.

You can use the `|{...}` syntax to generate a list of alternatives at runtime.
```ie
fruits = [apple banana cherry]
{x} ?(
    |{fruits}: > "a fruit"
    *:         > "something else"
)
```
This also supports nesting
```ie
{x} ?(
    (date=* fruit=|{fruits}): > "a fruit on {1}"
    *:         > "something else"
)
```

Use `{list}...` to splice the elements of a list into a list pattern, or `{object}...` to splice the entries of an object into an object pattern.

```ie
{history} ?([{intro}... ++]) > "the history starts with the intro"
{person} ?(({required}... ++)) > "person has all the required fields"
```


The special match `~` will be chosen in `?`, `@` and `@@` whenever an interpolation failed. It also matches partially failed interpolations such as `foo_{sdfasdfad} ?( ~: print(text='sdfasdfad was undefined so this match was selected.') *: { } )`. It works with indices and object keys like `{obj[absent]}`. Reading an unassigned key is normally a validation error, but a `~` makes that read legal and catches the miss instead. Nothing else matches an undefined subject — not even `*` — so it falls through every ordinary rule to the `~`.

```ie
{maybe_unset} ?(
    ~   : label = 'unset'
    '*' : label = 'has a value'
)
```

### Replacement Syntax

`{value} @ pattern : replacement` rewrites the value if the pattern matches and leaves it unchanged otherwise. Captures work exactly like in `?`.

```ie
age = 'Age 41'
age = {age} @ 'Age *' : {1}
```

`foo =@ ...` is shorthand for `foo = {foo} @ ...`.

```ie
age =@ 'Age *' : {1}
```

Use `@( ... )` for multiple rules. The first rule that matches is applied, and one of them has to match. Patterns and replacements can both be lists or objects, so a replacement rule is really just "match this shape, build that shape":

```ie
new_list = {old_list} @(
    [1 2 3]: [3 2 1]
    [* *]: [{2} {1}]
    *: {1}
)
d =@ (** divisor = 0) : (error = 'Division by zero.')
```

A replacement can be a proc that returns the new value.

```ie
names =@ [* *] : {
    first = {1}
    return('{first} and {2}')
}
```

`@@` keeps applying the rules until the value stops changing or no rule matches.

```ie
text =@@ '*  *' : '{1} {2}'  .. collapse all double spaces
```

## Proc Composition

Use procs to group multiple expressions:

```ie
{
    print(text = A)
    print(text = B)
}
```

Use `&` to run branches concurrently and wait for all of them:

```ie
sleep(seconds = 1) & sleep(seconds = 1) & print(text = done)
```

Use `|` to race branches and cancel the others once one finishes:

```ie
sleep(seconds = 1) | sleep(seconds = 2)
```

## Commands

### `print`
Fields: `text`

Prints text without adding a linebreak. `> text` is shorthand for `print(text = text)`. An image blob interpolated into the text renders inline on terminals that support the kitty graphics protocol (kitty, ghostty) and falls back to a `[image: <path>]` placeholder elsewhere.

```ie
print(text = 'Hello\n')
```

Color and text attributes are written _inline_ with style keys (see [Style keys](#style-keys)) — there is no `color` argument. A style takes effect where it appears and an implicit `{RESET}` is added at the end of every printed string, so styling never bleeds into the next `print`:

```ie
print(text = '{RED}danger{RESET} and {BOLD}{#FF8800}custom{RESET}\n')
print(text = 'plain again\n')
```

Add a size to an image interpolation with `@`. `{img@50%}` scales the image to 50% of the terminal width (preserving aspect ratio); `{img@40}` sizes it to an explicit number of columns. With no modifier the image is shown at its natural size, capped at the terminal width so it always fits horizontally (a small image is unchanged; a large one shrinks to fit).

```ie
print(text = 'Here:\n{img@50%}\n')
```

A single-row image (size it down, e.g. `{icon@4%}`) flows inline, so text can sit on either side of it on the same row. A taller image is block-level: it reserves its own rectangle of cells, following output flows below it, and the view scrolls. Text before or after a block image on the same `{...}` line therefore ends up above/below it, since a multi-row image can't share one text row in a cell grid — give a large image its own line for predictable layout. Images are removed from the terminal when the program exits, including on a crash.

Each image's pixel data is transmitted to the terminal only once; what gets stored in the scrollback and re-emitted on every redraw (resize, scroll, repaint, or each interactive frame of a `user_choice`) is a tiny *placement* referring to the already-uploaded image by id. So showing an image is cheap to keep on screen, and a long session never re-sends the same payload.

### `clear`

Clears output and the screen.

```ie
clear()
```

### `sleep`
Fields: `seconds`

Sleeps for the given duration. Accepts numbers or a math expression string.

```ie
sleep(seconds = "0.5")
```

### `unescape`
Fields: `item`

Unescapes `\{` and `\}` and re-interpolates.

```ie
text = unescape(item = 'Use \{name\}')
```

### `write`
Fields: `item`, `path`

Writes `item` to a file after unescaping. Relative paths are resolved against the program file directory.

```ie
write(item = '{foo}' path = 'foo/bar/baz')
```

### `open`
Fields: `uri`

Optional fields: `mime`

Loads a file or URL. A text file comes back as a plain string; an image or other binary file comes back as a blob that holds its bytes inline (read eagerly at `open` time, base64). The blob is self-contained: using it later (sent to `chat`, drawn to the terminal) or restoring it from a save never re-reads the source, so a moved or deleted file can't make a later use fail. The type is taken from a recognised extension (or `mime`), and otherwise — an extensionless local file like `./notes` — from the content itself: the file is read as a string if it decodes as UTF-8 text, and stays a blob if it looks binary. Bare paths and `file://` are resolved against the program file directory; `http(s)://` URLs work too (the bytes are fetched at `open` time; only remote *text* comes back as a string). An extensionless URL (e.g. a `https://huggingface.co/...` page) is classified by the response `Content-Type`, so an HTML page comes back as a string rather than an unusable blob. `mime` overrides the type when the extension is missing or wrong.

```ie
notes = open(uri = 'notes.md')      .. text file       -> a string
data  = open(uri = 'data')          .. no extension, text content -> a string
avatar = open(uri = 'avatar.png')   .. image file      -> a blob
```

### `shell`
Fields: `command`

Optional fields: `stdin`, `cwd`, `timeout`, `max_output`

Runs `command` through the host shell (`sh -c`, or `cmd /C` on Windows) and returns an object `(exit_code, stdout, stderr)` of strings, so failure is handled by reading the result rather than by aborting. There is no sandbox — the command runs with the engine's own privileges. `timeout` is in seconds (default 30) and kills a hung command, reporting exit code `124`; `max_output` is in bytes (default 1 MiB, i.e. 1048576) and caps each captured stream so a runaway command cannot exhaust memory. `stdin` is piped to the command; `cwd` defaults to the program file directory.

```ie
( exit_code = code stdout = out stderr = err ) = shell(command = 'ls -la')
{code} ?(
    '0' : print(text = 'files:\n{out}\n')
    '*' : print(text = 'failed ({code}): {err}\n')
)
```

### `show_inserts`

Shows the current `state.inserts`.

```ie
show_inserts()
```

### `random_choice`
Fields: `list`

Returns a random element from `list`.

```ie
color = random_choice(list = ['red' 'green'])
```

### `shuffle`
Fields: `list`

Returns the elements of `list` in random order.

```ie
deck = shuffle(list = {deck})
```

### `list_join`
Fields: `list`

Optional fields: `before`, `between`, `after` (each defaults to `''`)

Joins list items into a string with prefix/suffix.

```ie
nums = list_join(list = [1 2 3] before = '[' between = ', ' after = ']')
```

### `text_split`
Fields: `item`, `between`

Optional fields: `trim_entries` (strip leading/trailing whitespace from each piece), `discard_empty` (drop pieces that are empty after splitting)

Splits `item` on the `between` separator into a list of strings. `between` must not be empty.

```ie
items = text_split(item = "one\n---\ntwo" between = "\n---\n")
```

### `strip`
Fields: `text`

Optional fields: `chars` (defaults to all whitespace)

Removes leading and trailing characters from `text`. `chars` is a string treated as a *set* of characters — every character in it is stripped from both ends, in any order, until a character not in the set is reached. With `chars` omitted, all whitespace is stripped; an explicit empty `chars` strips nothing.

```ie
trimmed = strip(text = '  hello  ')              .. 'hello' (whitespace)
edges   = strip(text = 'aabbcbc' chars = 'ac')  .. 'bbcb'
```

### `list_concat`
Fields: `lists`

Concatenates a list of lists.

```ie
all = list_concat(lists = [[1] [2 3]])
```

### `list_append`
Fields: `list`, `item`

Appends `item` to `list`.

```ie
all = list_append(list = [1 2] item = 3)
```

### `list_remove`
Fields: `list`, `item`

Removes the first matching `item` from `list` if present.

```ie
rest = list_remove(list = [1 2 2] item = 2)
```

### `list_index`
Fields: `list`, `index`

1-based indexing; negative indices count from the end.

```ie
last = list_index(list = ['a' 'b' 'c'] index = -1)
```

### `list_slice`
Fields: `list`, `from_index`, `to_index`

1-based, right-inclusive slicing; indices may be math expressions.

```ie
mid = list_slice(list = [1 2 3 4] from_index = 2 to_index = 3)
```

### `range`
Fields: `from`, `to`

Returns the list of whole numbers from `from` to `to`, both included; `from` and `to` may be math expressions. When `to` is below `from`, the list is empty, so `range(from = 1 to = {n})` has `n` elements even when `n` is 0.

```ie
nums = range(from = 1 to = 5)          .. [1 2 3 4 5]
rest = range(from = 2 to = '{n} - 1')
```

### `user_input`
Fields: `prompt`
Optional field: `default` (defaults to `''`)

Prompts the user; input is escaped before storing. `default` pre-fills the line, ready to accept or edit. The prompt may contain an image blob (with optional `@` sizing), rendered inline like `print`.

```ie
name = user_input(prompt = 'Who is this? {face@30%} ')
title = user_input(prompt = 'Title? ' default = '{last_title}')
```

`<` is shorthand for `user_input`. The prompt goes on the right, an optional default on the left.

```ie
name =< 'Who is this? '
title = '{last_title}' < 'Title? '
```

### `user_edit`
Fields: `item`

Writes `item` to a temporary file, opens the user's text editor, and stores the edited text. The editor is selected from `$VISUAL`, then `$EDITOR`, then `editor`, `nano`, or `vi`.

```ie
draft = user_edit(item = '{draft}')
```

### `user_choice`
Fields: `list`

Optional fields: `description` (defaults to `''`)

Presents a list to the user and stores the chosen item. `description` is an optional heading; an empty one shows no heading. Both the description and the options themselves may be image blobs — an image option renders in its row, and the `@` size modifier works there too — so you can build a visual picker. The stored result is the chosen list item (the blob itself), not its rendered form.

```ie
size = user_choice(list = ['small' 'large'] description = 'Size')
pick = user_choice(list = [{photo_a@30%} {photo_b@30%}] description = 'Which photo?')
```

With a list on the left, `<` is shorthand for `user_choice`.

```ie
size = [small large] < Size
pick = {photos} < 'Which photo?'
```

### `await_insert`
Fields: (unnamed)

Blocks until the insert with the given name has a non-empty value. An empty string, an empty list, and an unassigned key all count as empty (so assigning `""` does not release it); any other value is non-empty. After it returns, `name` is provably defined, so a following `{name}` interpolation is allowed.

```ie
await_insert(user_input)
```

`name` is checked the same way an interpolation is: it must be assignable on some path that can reach the await — assigned earlier on every path, or written by a concurrent sibling branch (the cross-branch wait an await exists for). A key written nowhere reachable is a typo and is rejected before the program runs.

### `await_empty`
Fields: (unnamed)

The inverse of `await_insert`: blocks while `name` holds a non-empty value, returning the moment it is empty (`""`, `[]`, `()`) or unset. An unassigned key is already empty, so this returns immediately. A producer releases a waiter either by emptying the key (`name = ""`) or by deleting it — an absent key is empty, so both work. Unlike `await_insert`, it does not make `name` defined afterward — it may return with the key empty or unset. `name` gets the same reachability check as `await_insert`'s.

```ie
await_empty(lock)
```

### `label`
Fields: (unnamed)

Defines a label for `goto`.

```ie
label(start)
```

### `goto`
Fields: (unnamed) — a label in the current scope or any enclosing scope.

Jumps to the named label. Inside a parallel branch it ends that branch — a `|` race then cancels the siblings, a `&` wait lets them finish — and the jump happens once control leaves the parallel block.

```ie
goto(start)
```

### `delete`
Fields: `wildcards`

Deletes inserts matching wildcard patterns.

```ie
delete(wildcards = ['user_*'])
```

You can also assign to `~` to delete.
```ie
delete(wildcards=[foo])
.. is equivalent to
foo = ~
```

### `delete_except`
Fields: `wildcards`

Deletes all inserts except those matching wildcard patterns.

```ie
delete_except(wildcards = ['user_*'])
```

### `#( ... )` math

Evaluates a mathematical expression. Supports `+ - * / ^ % < <= == >= >` and parentheses. Comparisons evaluate to `1` or `0`. Interpolate numbers with `{...}`, refer to lists by their bare name.

```ie
result = #(max(1, 2, 3) + length(items))
half = #({n} / 2)
```

Functions: `abs ceil clamp(x, lo, hi) exp floor length log max mean min rand randint(lo, hi) randn round sign sum trunc`, and the constants `pi` and `e`. `rand()` is a uniform sampling over [0,1) while `randn()` is a draw from a standard normal distribution. `randint` includes both ends.

Results are exact decimals, so `#(0.1 + 0.2)` is `0.3`. Use `round(...)` to get a whole number.

### `chat`
Fields: Either `messages` (a list of message objects according to the OpenAI API) or `prompt` (a single user message).

Optional shorthand: `system` — a system message prepended to the conversation.

`chat` returns an object `(reasoning, content, output, n_outputs_done, tool_calls)`: `reasoning` is the model's separate chain-of-thought (empty unless the backend exposes it), `content` is the assistant's text as it came, `output` is what `start_str`/`stop_str` and `n_outputs` pulled out of that text, `n_outputs_done` is how many outputs finished, and `tool_calls` is the list of native tool calls it made this turn (empty if none). With no extraction asked for, `output` is the whole `content`. `reasoning`, `content` and `tool_calls` are also valid keys in a message object, though it depends on the LLM template to decide what is actually exposed to the LLM. Destructure the parts you need:

```ie
( content = reply ++ ) = chat(prompt = 'Capital of France?')   .. just the text
( content = answer tool_calls = calls ++ ) = chat(messages = {history})

( output = answer ++ ) = chat(                                 .. just what is between the tags
    prompt = 'Capital of France?'
    start_str = <answer>
    stop_str = </answer>
)
```

A bare `reply = chat(...)` binds the whole object. Reach into it by indexing — `{reply[content]}` — or destructure it, either at the call (above) or later from the bound value:

```ie
reply = chat(prompt = 'Capital of France?')
answer = 'The model said: {reply[content]}'
( content = text ++ ) = {reply}
```

Optional engine-handled fields:

- `n_outputs` — how many `start_str`/`stop_str` sections to take from the reply; more than one makes `output` a list of strings instead of a single string, numbered as they stream. `-1` takes however many the model emits. Default: 1.
- `start_str`, `stop_str` — capture only the text between these delimiters as `output` (e.g. pull the answer out of `<answer>…</answer>`). Set both or neither.
- `hide_start_str`, `hide_stop_str` — suppress the text between these delimiters from the streamed terminal display only; it does not change what is captured.
- `show` — whether normal assistant output is streamed to the terminal.
- `show_thinking` — stream the model's separate reasoning deltas in gray when the backend exposes them; reasoning is displayed but never part of the output.
- `choices_list` — constrain the reply to one of the given strings (compiled into a JSON-schema enum); the chosen string becomes `output`.
- `extra_body` — extra JSON merged verbatim into the request body, for provider features like `response_format` or `grammar` (see below).
- `api_url`, `api_key` — the endpoint URL and credential. If unset, `chat` reads them from the environment variables `OPENAI_BASE_URL` and `OPENAI_API_KEY`. You may want to use environment variable for keys, so they don't end up in your program. Without either, `chat` connects to `http://0.0.0.0:8080`, which is the default port of llama.cpp.
- `enable_tts` — set to `true` or `false`, controls whether audio is generated (default: false). `chat` supports all arguments of `speak`.

Optional request fields: any OpenAI-style request args such as `model`, `max_completion_tokens`, `temperature`, `seed`, and `stop`.

Global defaults — `generation_args`. `generation_args(...)` at the top of the program sets `chat` arguments globally; it is not a separate thing with its own schema. Anything you can pass to `chat(...)` you can set in `generation_args`, and vice versa — `model`, `temperature`, `extra_body`, `system`, even `prompt`/`messages` — and a `chat(...)` call overrides those defaults per key. So a shared `system` prompt or a fixed `model` is written once:

```ie
generation_args(model = 'qwen3.8-27B' system = 'You are concise.')

( content = quick ++)  = chat(prompt = 'Capital of France?')     .. inherits model + system
( content = formal ++) = chat(prompt = 'Draft a memo.' system = 'You are a formal writer.')  .. overrides system
```

`generation_args` values are evaluated per `chat` call, not once at load, so they track the inserts as they are at that moment:

```ie
generation_args(model = 'qwen3.8-27B' show = {blind} @( true: false  false: true ))
```

A per-call `messages` or `prompt` replaces an inherited one of the other kind wholesale (a `messages` conversation is self-contained, so an inherited `system`/`prompt` is dropped); an inherited `system` still applies under a per-call `prompt`.

```ie
( content = reply ++) = chat(
    messages = [(role = user content = Hi)]
    model = 'qwen3.8-27B' 
)
```

An assistant message carries `reasoning` alongside its `content`, sent as the `reasoning_content` field a thinking model's chat template reads. Most templates render it only for the newest assistant turn and drop it from earlier ones, so replaying a long history costs nothing but rarely changes much:

```ie
( content = text reasoning = thought ++ ) = chat(messages = {history})
history = list_append(list = {history} item = (role = assistant content = "{text}" reasoning = "{thought}"))
```

Shorthand:

```ie
( content = reply ++) = chat(
    system = 'You are concise.'
    prompt = Hi
    model = 'qwen3.8-27B' 
)
```

A message's content can include images. Interpolate a blob from `open` into the text and it desugars into the provider's image format, positioned exactly where you wrote it:

```ie
avatar = open(uri = 'avatar.png')
( content = reply ++) = chat(
    messages = [(role = user content = 'What is in this image? {avatar}')]
    model = 'qwen3.8-27B' 
)
```

A local image is inlined as a base64 `data:` URL; a remote `http(s)://` image is passed by URL for the provider to fetch.

#### Native tool calls

Declare tools with the standard OpenAI `tools` request field (and optional `tool_choice`); both are passed through verbatim, so set them on `chat(...)` or globally in `generation_args`:

```ie
generation_args(
    tools = [
        ( type = function  function = (
            name = shell
            description = "Run a POSIX shell command."
            parameters = ( type = object
                properties = ( command = ( type = string ) )
                required = [ command ] ) ) )
    ]
)
```

When the model calls a tool, the call lands in `chat`'s `tool_calls` — a list of `(id, name, arguments)` objects, where `arguments` is the model's JSON parsed into an object (or an `Error: …` string if the model emitted malformed JSON). Run the tool yourself, then feed the result back as two messages: the assistant's turn carrying the `tool_calls`, and a `role = tool` message whose `tool_call_id` matches the call's `id`. The engine converts the program-shape `tool_calls` into the OpenAI wire format on the way out.

```ie
( content = text tool_calls = calls ++ ) = chat(messages = {history})
[ ( id = cid name = cname arguments = ( command = command ) ) ] = {calls}
( exit_code = code stdout = out ++ ) = shell(command = "{command}")
history = list_concat(lists = [ {history} [
    ( role = assistant  tool_calls = {calls} )
    ( role = tool  tool_call_id = "{cid}"  content = "{out}" )
] ])
```


### `speak`
Fields: `text`, `voice_sample_path` — a reference `.wav` (5 to 15 seconds of clean, single-speaker speech) whose voice is cloned. Relative paths resolve against the program file directory. `voice_transcript_path` — our tts model requires a transcript of the sample, specify the path to its text file here.

Optional voice controls:

- `voice_speed` — delivery rate; the clip comes out `1/voice_speed` as long, at unchanged pitch. Can be any positive number. If the speed is higher than the tts engine can generate audio, you may encounter stuttering. Default: `1`.
- `tts_instruction` — Prompt to direct delivery, e.g. "A tense and emotional speech.".

All of these arguments can also be set in `generation_args`.

Speaks `text` aloud using Breeze TTS 2. The model files (6.3 GB) download automatically on first use and are cached. Audio plays through a small local web page: when a program uses TTS, the engine prints a `http://127.0.0.1:<port>` URL and tries to open it in your browser (set the port with `--audio-port`). Because playback is in the browser, TTS is active only in the interactive terminal UI, not in `--session` agent mode.

```ie
speak(text = 'Hello!' voice_sample_path = voices/my_reference.wav voice_transcript_path = voices/my_reference.txt )

.. Half again as fast, and whispered:
speak(
    text = 'Hello!'
    voice_sample_path = 'voices/my_reference.wav'
    voice_transcript_path = 'voices/my_reference.txt'
    voice_speed = '1.5'
    tts_instruction = 'A quiet whisper.'
)
```

`chat` can speak its streamed reply the same way — pass these arguments to `chat(...)`, set `enable_tts = true`, and the reply is spoken sentence-by-sentence as it generates.

TTS needs CUDA. As an experimental feature, TTS can currently only be enabled through the nix package with ttsSupport = true, though it is enabled by default in the Rust crate.

## Extra Features

### Capturing prompt edits

This is useful for when you want to generate accepted-rejected pairs for DPO finetuning. If nix compiled with `editPairsSupport`, the `--edit-pairs-file PATH` option allows you to set an output path. If a path is set, after every llm generation within a program, the main menu will now feature the new Option *Edit Last Output (Pairs File)*, which will let you edit the context, as well as the rejected and chosen samples and save them as a jsonl to `PATH`.

### Agent mode

Agent mode lets a non-interactive driver (such as a coding agent) run a program turn by turn, with no terminal. A program runs until it can make no further progress without your input — that is, until `user_input`/`user_choice`/`user_edit` is the only thing left to do — then it saves a session and exits. You continue it with another invocation, supplying one answer. The session is a single JSON file holding the serialized state, the full printed transcript, and the pending request, so each call resumes exactly where the last halted.

```bash
# Start: run to the first input request, print the transcript + request, save the session file.
interpolation-engine myprogram.ie --session /tmp/ta.session

# Continue: supply one answer, run to the next request (or the end), print what happened.
interpolation-engine --session /tmp/ta.session --input "go north"

# Peek: re-print the current transcript + pending request without running anything.
interpolation-engine --session /tmp/ta.session
```

