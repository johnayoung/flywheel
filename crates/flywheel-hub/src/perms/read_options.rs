use super::shell::Word;
use std::iter::Peekable;
use std::str::Chars;

struct Accepts {
    flags: &'static str,
    attached: &'static str,
    valued: &'static str,
    long: &'static [&'static str],
}

const NOTHING: Accepts = Accepts {
    flags: "",
    attached: "",
    valued: "",
    long: &[],
};

const GREP: Accepts = Accepts {
    flags: "0123456789EFGPivwxycLlobHhnqsTZaIrRUz",
    valued: "efmABCdD",
    long: &[
        "after-context= before-context= context= basic-regexp binary-files= byte-offset color? \
         colour? count dereference-recursive directories= devices= exclude= exclude-dir= \
         exclude-from= extended-regexp file= files-with-matches files-without-match fixed-strings \
         ignore-case include= initial-tab invert-match line-buffered line-number line-regexp \
         max-count= no-filename no-ignore-case no-messages null null-data only-matching \
         perl-regexp quiet recursive regexp= silent text with-filename word-regexp help version",
    ],
    ..NOTHING
};

const GIT_REVISIONS: &str = "abbrev? abbrev-commit after= all all-match author= \
    author-date-order basic-regexp before= bisect boundary branches? cherry cherry-mark \
    cherry-pick children clear-decorations committer= count date= date-order decorate? \
    decorate-refs= decorate-refs-exclude= dense disk-usage? do-walk encoding= exclude= \
    extended-regexp first-parent fixed-strings follow format= full-history full-diff glob= graph \
    grep= header ignore-missing invert-grep left-only left-right log-size mailmap max-age= \
    max-count= max-parents= merge merges min-age= min-parents= no-max-parents no-min-parents \
    no-walk? not notes? objects objects-edge oneline parents perl-regexp pretty? quiet reflog \
    regexp-ignore-case relative-date remotes? reverse right-only show-linear-break? show-notes? \
    show-pulls simplify-by-decoration simplify-merges since= skip= source sparse tags? timestamp \
    topo-order until= use-mailmap walk-reflogs ancestry-path? combined-all-paths";

const GIT_DIFFS: &str = "anchored= base binary break-rewrites? cached cc check color? \
    color-moved? color-moved-ws= color-words? compact-summary cumulative diff-algorithm= \
    diff-filter= dirstat? dirstat-by-file? dst-prefix= exit-code find-copies? \
    find-copies-harder find-object= find-renames? full-index function-context histogram \
    ignore-all-space ignore-blank-lines ignore-cr-at-eol ignore-matching-lines= \
    ignore-space-at-eol ignore-space-change ignore-submodules? indent-heuristic \
    inter-hunk-context= irreversible-delete ita-invisible-in-index line-prefix= merge-base \
    minimal name-only name-status no-ext-diff no-index no-textconv numstat ours patch \
    patch-with-raw patch-with-stat patience pickaxe-all pickaxe-regex prefix quiet raw \
    relative? rename-empty renames shortstat skip-to= src-prefix= staged stat? stat-count= \
    stat-graph-width= stat-name-width= stat-width= submodule? summary text theirs unified= \
    word-diff? word-diff-regex= ws-error-highlight=";

const GIT_LOG: Accepts = Accepts {
    flags: "0123456789abcegimpqrstuvwzEFPRW",
    attached: "BCDMX",
    valued: "nlSGILU",
    long: &[GIT_REVISIONS, GIT_DIFFS],
};

const GIT_DIFF: Accepts = Accepts {
    flags: "0123abcpqrstuwzRW",
    attached: "BCDMX",
    valued: "lSGIU",
    long: &[GIT_DIFFS],
};

const FIND: &str = "-H -L -P -a -and -o -or -not -true -false -print -print0 -printf -prune \
    -quit -depth -daystart -follow -mount -xdev -empty -readable -writable -executable -nouser \
    -nogroup -ls -name -iname -path -ipath -wholename -iwholename -regex -iregex -regextype \
    -lname -ilname -type -xtype -maxdepth -mindepth -size -links -inum -samefile -perm -user \
    -group -uid -gid -mtime -mmin -atime -amin -ctime -cmin -newer -anewer -cnewer -newermt \
    -newerat -newerct -newermm";

const SED: &str = "only sed -n 'RANGEp' is known to only read";

fn plain(program: &str) -> Option<Accepts> {
    Some(match program {
        "ls" => Accepts {
            flags: "aAbBcCdDfFgGhHiklLmnNopqQrRsStuUvxXZ1",
            valued: "ITw",
            long: &[
                "all almost-all author escape block-size= ignore-backups color? directory dired \
                 classify? file-type format= full-time group-directories-first no-group \
                 human-readable si dereference-command-line \
                 dereference-command-line-symlink-to-dir hide= hyperlink? indicator-style= inode \
                 ignore= kibibytes dereference numeric-uid-gid literal hide-control-chars \
                 show-control-chars quote-name quoting-style= reverse recursive size sort= time= \
                 time-style= tabsize= width= context zero help version",
            ],
            ..NOTHING
        },
        "cat" => Accepts {
            flags: "AbeEnstTuv",
            long: &[
                "show-all number-nonblank show-ends number squeeze-blank show-tabs \
                 show-nonprinting help version",
            ],
            ..NOTHING
        },
        "head" | "tail" => Accepts {
            flags: "0123456789qvz",
            valued: "cn",
            long: &["bytes= lines= quiet silent verbose zero-terminated help version"],
            ..NOTHING
        },
        "wc" => Accepts {
            flags: "clLmw",
            long: &["bytes chars lines max-line-length words help version"],
            ..NOTHING
        },
        "grep" | "egrep" | "fgrep" => GREP,
        "rg" => Accepts {
            flags: "0abcFhHiIlLnNopPqsSuUvVwx.",
            valued: "ABCdeEfgjmMrtT",
            long: &[
                "after-context= before-context= context= auto-hybrid-regex binary block-buffered \
                 byte-offset case-sensitive color= colors= column context-separator= count \
                 count-matches crlf debug dfa-size-limit= encoding= engine= \
                 field-context-separator= field-match-separator= file= files files-with-matches \
                 files-without-match fixed-strings follow glob= glob-case-insensitive heading \
                 help hidden iglob= ignore-case ignore-file= ignore-file-case-insensitive \
                 include-zero invert-match json line-buffered line-number line-regexp \
                 max-columns= max-columns-preview max-count= max-depth= max-filesize= mmap \
                 multiline multiline-dotall no-config no-context-separator no-filename no-follow \
                 no-heading no-hidden no-ignore no-ignore-dot no-ignore-exclude no-ignore-files \
                 no-ignore-global no-ignore-messages no-ignore-parent no-ignore-vcs \
                 no-line-number no-messages no-mmap no-require-git no-unicode null null-data \
                 one-file-system only-matching passthru path-separator= pcre2 pcre2-version \
                 pretty quiet regex-size-limit= regexp= replace= smart-case sort= sortr= stats \
                 stop-on-nonmatch text threads= trim type= type-add= type-clear= type-list \
                 type-not= unrestricted version vimgrep with-filename word-regexp",
            ],
            ..NOTHING
        },
        "pwd" | "cd" => Accepts {
            flags: "LP",
            ..NOTHING
        },
        "which" => Accepts {
            flags: "a",
            ..NOTHING
        },
        "stat" => Accepts {
            flags: "Lft",
            valued: "c",
            long: &["dereference file-system cached= format= printf= terse help version"],
            ..NOTHING
        },
        "du" => Accepts {
            flags: "0abcDHhklLmPSsx",
            valued: "BdtX",
            long: &[
                "null all apparent-size block-size= bytes total dereference-args max-depth= \
                 human-readable inodes dereference count-links no-dereference separate-dirs si \
                 summarize threshold= time? time-style= exclude= exclude-from= one-file-system \
                 help version",
            ],
            ..NOTHING
        },
        "df" => Accepts {
            flags: "ahHiklPTv",
            valued: "Btx",
            long: &[
                "all block-size= human-readable si inodes local no-sync portability total type= \
                 print-type exclude-type= help version",
            ],
            ..NOTHING
        },
        "diff" => Accepts {
            flags: "0123456789qscuenyptTrNiEZbwBad",
            valued: "CUWFxXSI",
            long: &[
                "normal brief report-identical-files context? unified? ed rcs side-by-side \
                 width= left-column suppress-common-lines show-c-function show-function-line= \
                 label= expand-tabs initial-tab tabsize= suppress-blank-empty recursive \
                 no-dereference new-file unidirectional-new-file ignore-file-name-case \
                 no-ignore-file-name-case exclude= exclude-from= starting-file= from-file= \
                 to-file= ignore-case ignore-tab-expansion ignore-trailing-space \
                 ignore-space-change ignore-all-space ignore-blank-lines ignore-matching-lines= \
                 text strip-trailing-cr minimal horizon-lines= speed-large-files color? palette= \
                 help version",
            ],
            ..NOTHING
        },
        "cmp" => Accepts {
            flags: "bls",
            valued: "in",
            long: &["print-bytes ignore-initial= verbose bytes= quiet silent help version"],
            ..NOTHING
        },
        "cut" => Accepts {
            flags: "nsz",
            valued: "bcdf",
            long: &[
                "bytes= characters= delimiter= fields= complement only-delimited \
                 output-delimiter= zero-terminated help version",
            ],
            ..NOTHING
        },
        "tr" => Accepts {
            flags: "cCdst",
            long: &["complement delete squeeze-repeats truncate-set1 help version"],
            ..NOTHING
        },
        "nl" => Accepts {
            flags: "p",
            valued: "bdfhilnsvw",
            long: &[
                "body-numbering= section-delimiter= footer-numbering= header-numbering= \
                 line-increment= join-blank-lines= number-format= no-renumber number-separator= \
                 starting-line-number= number-width= help version",
            ],
            ..NOTHING
        },
        "basename" => Accepts {
            flags: "az",
            valued: "s",
            long: &["multiple suffix= zero help version"],
            ..NOTHING
        },
        "dirname" => Accepts {
            flags: "z",
            long: &["zero help version"],
            ..NOTHING
        },
        "realpath" => Accepts {
            flags: "emLPqsz",
            long: &[
                "canonicalize-existing canonicalize-missing logical physical quiet relative-to= \
                 relative-base= strip no-symlinks zero help version",
            ],
            ..NOTHING
        },
        "readlink" => Accepts {
            flags: "femnqsvz",
            long: &[
                "canonicalize canonicalize-existing canonicalize-missing no-newline quiet silent \
                 verbose zero help version",
            ],
            ..NOTHING
        },
        "jq" => Accepts {
            flags: "nrscaSeCMRjhV",
            valued: "f",
            long: &[
                "null-input raw-output slurp compact-output ascii-output sort-keys exit-status \
                 color-output monochrome-output raw-input join-output seq stream tab indent= arg= \
                 argjson= slurpfile= rawfile= args jsonargs from-file= help version",
            ],
            ..NOTHING
        },
        "sort" => Accepts {
            flags: "bdfgiMhnRrVcCmsuz",
            valued: "kt",
            long: &[
                "ignore-leading-blanks dictionary-order ignore-case general-numeric-sort \
                 ignore-nonprinting month-sort human-numeric-sort numeric-sort random-sort \
                 reverse sort= version-sort check? debug key= merge stable field-separator= \
                 unique zero-terminated help version",
            ],
            ..NOTHING
        },
        _ => return None,
    })
}

fn git(verb: &str) -> Option<Accepts> {
    Some(match verb {
        "log" | "show" | "rev-list" | "shortlog" => GIT_LOG,
        "diff" => GIT_DIFF,
        "status" => Accepts {
            flags: "sbvz",
            attached: "uM",
            long: &[
                "short branch show-stash porcelain? long verbose null untracked-files? ignored? \
                 ignore-submodules? column? ahead-behind renames find-renames?",
            ],
            ..NOTHING
        },
        "rev-parse" => Accepts {
            flags: "q",
            long: &[
                "abbrev-ref? absolute-git-dir all branches? default= disambiguate= \
                 git-common-dir git-dir git-path= glob= exclude= is-bare-repository \
                 is-inside-git-dir is-inside-work-tree is-shallow-repository not quiet remotes? \
                 revs-only short? show-cdup show-object-format? show-prefix \
                 show-superproject-working-tree show-toplevel since= symbolic \
                 symbolic-full-name tags? until= verify flags revs path-format=",
            ],
            ..NOTHING
        },
        "ls-files" => Accepts {
            flags: "ztvfcdmoisku",
            valued: "xX",
            long: &[
                "cached deleted modified others ignored stage killed directory eol \
                 empty-directory unmerged resolve-undo exclude= exclude-from= \
                 exclude-per-directory= exclude-standard full-name recurse-submodules \
                 error-unmatch with-tree= abbrev? debug deduplicate format= sparse",
            ],
            ..NOTHING
        },
        "ls-tree" => Accepts {
            flags: "drtzl",
            long: &["long name-only name-status full-name full-tree abbrev? object-only format="],
            ..NOTHING
        },
        "cat-file" => Accepts {
            flags: "tsep",
            long: &[
                "batch? batch-check? buffer allow-unknown-type follow-symlinks \
                 batch-all-objects unordered",
            ],
            ..NOTHING
        },
        "blame" => Accepts {
            flags: "bfnpctlsew",
            attached: "CM",
            valued: "LS",
            long: &[
                "incremental root show-stats progress score-debug show-name show-number \
                 porcelain line-porcelain show-email ignore-rev= ignore-revs-file= color-lines \
                 color-by-age minimal abbrev? date= first-parent reverse since=",
            ],
        },
        "merge-base" => Accepts {
            flags: "a",
            long: &["all octopus independent is-ancestor fork-point"],
            ..NOTHING
        },
        "describe" => Accepts {
            long: &[
                "contains debug all tags long first-parent abbrev? exact-match candidates= \
                 match= exclude= always dirty? broken?",
            ],
            ..NOTHING
        },
        "grep" => Accepts {
            flags: "0123456789viwaIrEGFPnhHlLzocpWq",
            valued: "ABCefm",
            long: &[
                "cached no-index untracked exclude-standard recurse-submodules invert-match \
                 ignore-case word-regexp text recursive max-depth= extended-regexp basic-regexp \
                 fixed-strings perl-regexp line-number column full-name files-with-matches \
                 name-only files-without-match null only-matching count color? break heading \
                 context= before-context= after-context= threads= show-function \
                 function-context and or not quiet all-match max-count=",
            ],
            ..NOTHING
        },
        "show-ref" => Accepts {
            flags: "dq",
            attached: "s",
            long: &["tags heads branches verify head dereference hash? abbrev? quiet exists"],
            ..NOTHING
        },
        "for-each-ref" => Accepts {
            flags: "sp",
            long: &[
                "shell perl python tcl count= format= color? sort= points-at= merged= \
                 no-merged= contains= no-contains= ignore-case omit-empty exclude=",
            ],
            ..NOTHING
        },
        "name-rev" => Accepts {
            long: &["name-only tags refs= exclude= all stdin annotate-stdin undefined always"],
            ..NOTHING
        },
        _ => return None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expansion {
    Files,
    Group,
    Home,
    Split,
    Quoted,
}

fn expansions(raw: &str) -> Vec<(String, Expansion)> {
    let mut found = Vec::new();
    let mut before = String::new();
    let mut chars = raw.chars().peekable();
    let mut quoted = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' => before.extend(chars.next()),
            '"' => quoted = !quoted,
            '\'' if !quoted => before.extend(chars.by_ref().take_while(|c| *c != '\'')),
            '$' => match variable(&mut chars) {
                Some(name) => {
                    let kind = match name.as_str() {
                        _ if quoted => Expansion::Quoted,
                        "HOME" if before.is_empty() => Expansion::Home,
                        _ => Expansion::Split,
                    };
                    found.push((before.clone(), kind));
                    before.push_str(&name);
                }
                None => before.push(c),
            },
            '*' | '?' | '[' if !quoted => {
                found.push((before.clone(), Expansion::Files));
                before.push(c);
            }
            '(' if !quoted => found.push((before.clone(), Expansion::Group)),
            _ => before.push(c),
        }
    }
    found
}

fn variable(chars: &mut Peekable<Chars<'_>>) -> Option<String> {
    let first = *chars.peek()?;
    if "@*#?$!-{[".contains(first) || first.is_ascii_digit() {
        chars.next();
        return Some(first.to_string());
    }
    let mut name = String::new();
    while let Some(c) = chars.next_if(|c| c.is_ascii_alphanumeric() || *c == '_') {
        name.push(c);
    }
    (!name.is_empty()).then_some(name)
}

fn adds_no_option(word: &Word) -> Result<(), String> {
    for (before, expansion) in expansions(&word.raw) {
        let may_be_option = before.is_empty() || (before.starts_with('-') && !before.contains('='));
        match expansion {
            Expansion::Group => return Err("an unquoted (".into()),
            Expansion::Split => return Err("an unquoted variable could hold an option".into()),
            Expansion::Quoted if may_be_option => {
                return Err("a variable could hold an option".into());
            }
            Expansion::Files if may_be_option => {
                return Err(
                    "a file name matching the unquoted pattern could be read as an option: start \
                     the pattern with ./ or quote it"
                        .into(),
                );
            }
            Expansion::Files | Expansion::Quoted | Expansion::Home => {}
        }
    }
    Ok(())
}

fn long_known(accepts: &Accepts, name: &str, negatable: bool) -> Option<char> {
    let find = |name: &str| {
        accepts
            .long
            .iter()
            .flat_map(|names| names.split_whitespace())
            .find_map(|known| match known.strip_prefix(name)? {
                "" => Some(' '),
                "=" => Some('='),
                "?" => Some('?'),
                _ => None,
            })
    };
    find(name).or_else(|| {
        let positive = name.strip_prefix("no-").filter(|_| negatable)?;
        find(positive).map(|_| ' ')
    })
}

fn is_number(text: &str) -> bool {
    text.strip_prefix('-')
        .is_some_and(|n| n.starts_with(|c: char| c.is_ascii_digit()))
}

fn unknown(word: &Word) -> Result<(), String> {
    Err(format!("the hub does not know {} to only read", word.text))
}

fn has_value(word: &Word, next: Option<&Word>) -> Result<(), String> {
    match next {
        Some(next)
            if next.text.len() > 1 && next.text.starts_with('-') && !is_number(&next.text) =>
        {
            Err(format!("write the value of {} in the same word", word.text))
        }
        _ => Ok(()),
    }
}

fn known(args: &[Word], accepts: &Accepts, negatable: bool) -> Result<(), String> {
    let mut words = args.iter().peekable();
    while let Some(word) = words.next() {
        adds_no_option(word)?;
        let text = word.text.as_str();
        if text == "--" {
            return Ok(());
        }
        if let Some(long) = text.strip_prefix("--") {
            let (name, value) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (long, None),
            };
            match (long_known(accepts, name, negatable), value) {
                (Some('=' | '?'), Some(value))
                    if !value.contains("%G") && !value.contains("%(signature") => {}
                (Some('='), None) => has_value(word, words.peek().copied())?,
                (Some(_), None) => {}
                _ => return unknown(word),
            }
            continue;
        }
        let Some(letters) = text.strip_prefix('-') else {
            continue;
        };
        for (i, letter) in letters.char_indices() {
            if accepts.attached.contains(letter) {
                break;
            }
            if accepts.valued.contains(letter) {
                if i + letter.len_utf8() < letters.len() {
                    break;
                }
                if letter == 'e' {
                    words.next().map_or(Ok(()), adds_no_option)?;
                } else {
                    has_value(word, words.peek().copied())?;
                }
                break;
            }
            if !accepts.flags.contains(letter) {
                return unknown(word);
            }
        }
    }
    Ok(())
}

fn find_reads(args: &[Word]) -> Result<(), String> {
    args.iter().try_for_each(adds_no_option)?;
    let mut words = args.iter();
    while let Some(word) = words.next() {
        let text = word.text.as_str();
        if text == "-perm" {
            words.next();
        } else if text.starts_with('-')
            && !is_number(text)
            && !FIND.split_whitespace().any(|known| known == text)
        {
            return unknown(word);
        }
    }
    Ok(())
}

fn sed_reads(args: &[Word]) -> Result<(), String> {
    let [quiet, script, files @ ..] = args else {
        return Err(SED.into());
    };
    let range = script.text.strip_suffix('p').unwrap_or_default();
    let prints = quiet.text == "-n"
        && !range.is_empty()
        && range
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, ',' | '$'));
    if !prints || files.iter().any(|f| f.text.starts_with('-')) {
        return Err(SED.into());
    }
    args.iter().try_for_each(adds_no_option)
}

pub fn git_split(args: &[Word]) -> Option<(Vec<&Word>, &Word, &[Word])> {
    let mut rest = args;
    let mut dirs = Vec::new();
    loop {
        match rest {
            [flag, tail @ ..] if flag.text == "--no-pager" => rest = tail,
            [flag, dir, tail @ ..] if flag.text == "-C" => {
                dirs.push(dir);
                rest = tail;
            }
            [verb, tail @ ..] => return Some((dirs, verb, tail)),
            [] => return None,
        }
    }
}

fn git_reads(args: &[Word]) -> Result<(), String> {
    let Some((dirs, verb, rest)) = git_split(args) else {
        return Err("no git command".into());
    };
    if dirs.iter().any(|dir| !expansions(&dir.raw).is_empty()) {
        return Err("a folder the hub cannot read".into());
    }
    if verb.text == "branch" {
        return match rest {
            [only] if only.text == "--show-current" => Ok(()),
            _ => Err("git branch may change something".into()),
        };
    }
    match git(&verb.text) {
        Some(accepts) => known(rest, &accepts, true),
        None => Err(format!("git {} may change something", verb.text)),
    }
}

pub fn program_reads(program: &str, args: &[Word]) -> Result<(), String> {
    match program {
        "echo" | "true" | "false" => Ok(()),
        "find" => find_reads(args),
        "sed" => sed_reads(args),
        "git" => git_reads(args),
        _ => match plain(program) {
            Some(accepts) => known(args, &accepts, false),
            None => Err(format!("{program} may change something")),
        },
    }
}
