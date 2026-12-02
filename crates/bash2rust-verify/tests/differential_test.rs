//! Differential tests comparing `bash` execution against compiled `bash2rust` binaries.

use std::path::{Path, PathBuf};

use bash2rust_verify::{
    assert_differential_match, DifferentialReport, ExecutionResult, VerifyError,
};

fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

#[test]
fn differential_01_variables_basic() {
    assert_differential_match(fixture_path("01_variables_basic.sh")).expect("01 match");
}

#[test]
fn differential_04_if_basic() {
    assert_differential_match(fixture_path("04_if_basic.sh")).expect("04 match");
}

#[test]
fn differential_05_if_elif_else() {
    assert_differential_match(fixture_path("05_if_elif_else.sh")).expect("05 match");
}

#[test]
fn differential_06_nested_conditionals_and_or() {
    assert_differential_match(fixture_path("06_nested_conditionals_and_or.sh")).expect("06 match");
}

#[test]
fn differential_07_for_wordlist() {
    assert_differential_match(fixture_path("07_for_wordlist.sh")).expect("07 match");
}

#[test]
fn differential_11_command_substitution() {
    assert_differential_match(fixture_path("11_command_substitution.sh")).expect("11 match");
}

#[test]
fn differential_12_pipelines() {
    assert_differential_match(fixture_path("12_pipelines.sh")).expect("12 match");
}

#[test]
fn differential_13_file_checks() {
    assert_differential_match(fixture_path("13_file_checks.sh")).expect("13 match");
}

#[test]
fn differential_14_sysadmin_automation() {
    assert_differential_match(fixture_path("14_sysadmin_automation.sh")).expect("14 match");
}

#[test]
fn differential_15_string_interpolation() {
    assert_differential_match(fixture_path("15_string_interpolation.sh")).expect("15 match");
}

#[test]
fn differential_16_functions_local() {
    assert_differential_match(fixture_path("16_functions_local.sh")).expect("16 match");
}

#[test]
fn differential_17_redirections() {
    assert_differential_match(fixture_path("17_redirections.sh")).expect("17 match");
}

#[test]
fn differential_report_detects_and_formats_mismatch() {
    let report = DifferentialReport {
        script_path: PathBuf::from("example.sh"),
        bash: ExecutionResult {
            stdout: "hello\n".to_owned(),
            stderr: String::new(),
            exit_code: 0,
        },
        rust: ExecutionResult {
            stdout: "world\n".to_owned(),
            stderr: "warn\n".to_owned(),
            exit_code: 1,
        },
    };
    assert!(!report.matches());
    let rendered = report.to_string();
    assert!(rendered.contains("exit_code: bash=0 vs rust=1"));
    assert!(rendered.contains("stdout (bash): \"hello\\n\""));
    assert!(rendered.contains("stdout (rust): \"world\\n\""));
    assert!(rendered.contains("stderr (rust): \"warn\\n\""));

    let err = VerifyError::Mismatch(Box::new(report));
    assert!(err.to_string().contains("Differential mismatch"));
}

#[test]
fn differential_redirected_subshell_early_exit() {
    let dir = std::env::temp_dir().join(format!("bash2rust_redir_subshell_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let script = dir.join("redir_subshell_exit.sh");
    std::fs::write(
        &script,
        "#!/usr/bin/env bash\n( echo \"redir_line\"; exit 7 ) > out.txt\nrc=$?\necho \"after_redir:$rc:$(cat out.txt)\"\nrm -f out.txt\n",
    )
    .expect("write script");
    let res = assert_differential_match(&script);
    let _ = std::fs::remove_dir_all(&dir);
    res.expect("redirected subshell early exit match");
}

#[test]
fn differential_piped_fn_with_subshell() {
    let dir = std::env::temp_dir().join(format!("bash2rust_piped_sub_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let script = dir.join("piped_sub.sh");
    std::fs::write(
        &script,
        "#!/usr/bin/env bash\nfn_sub() {\n    ( read -r line; echo \"got:$line\" )\n}\necho \"hello_pipe\" | fn_sub\n",
    )
    .expect("write script");
    let res = assert_differential_match(&script);
    let _ = std::fs::remove_dir_all(&dir);
    res.expect("piped fn with subshell match");
}

#[test]
fn differential_static_source_inclusion() {
    let dir = std::env::temp_dir().join(format!("bash2rust_static_src_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let lib = dir.join("lib.sh");
    let main = dir.join("main.sh");
    std::fs::write(
        &lib,
        "LIB_VAL=\"from_lib:${1:-none}\"\nlib_greet() {\n    echo \"hi:$1:$LIB_VAL\"\n}\n",
    )
    .expect("write lib");
    std::fs::write(
        &main,
        format!(
            "#!/usr/bin/env bash\nsource \"{}\" \"arg1\"\necho \"$LIB_VAL\"\nlib_greet \"user\"\n",
            lib.display()
        ),
    )
    .expect("write main");
    let res = assert_differential_match(&main);
    let _ = std::fs::remove_dir_all(&dir);
    res.expect("static source inclusion match");
}

#[test]
fn differential_static_source_early_return() {
    let dir = std::env::temp_dir().join(format!("bash2rust_static_ret_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let lib = dir.join("lib_ret.sh");
    let main = dir.join("main_ret.sh");
    std::fs::write(&lib, "BEFORE_RET=\"yes\"\nreturn 0\nAFTER_RET=\"no\"\n")
        .expect("write lib_ret");
    std::fs::write(
        &main,
        format!(
            "#!/usr/bin/env bash\nsource \"{}\"\necho \"before=$BEFORE_RET:after=${{AFTER_RET:-unset}}\"\n",
            lib.display()
        ),
    )
    .expect("write main_ret");
    let res = assert_differential_match(&main);
    let _ = std::fs::remove_dir_all(&dir);
    res.expect("static source early return match");
}

#[test]
fn differential_redirected_source() {
    let dir = std::env::temp_dir().join(format!("bash2rust_redir_src_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let helper = dir.join("helper_redir.sh");
    let main = dir.join("main_redir.sh");
    let out_file = dir.join("src_out.txt");
    std::fs::write(&helper, "echo \"from_redir_src\"\nREDIR_VAR=\"ok\"\n")
        .expect("write helper_redir");
    std::fs::write(
        &main,
        format!(
            "#!/usr/bin/env bash\np=\"{}\"\nsource \"$p\" > \"{}\" 2>/dev/null\necho \"var=$REDIR_VAR:file=$(cat \"{}\")\"\n",
            helper.display(),
            out_file.display(),
            out_file.display()
        ),
    )
    .expect("write main_redir");
    let res = assert_differential_match(&main);
    let _ = std::fs::remove_dir_all(&dir);
    res.expect("redirected source match");
}

#[test]
fn differential_proc_subst_binary_array_append_and_local_scope() {
    let dir = std::env::temp_dir().join(format!("bash2rust_r7_diff_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let main = dir.join("main_r7.sh");
    std::fs::write(
        &main,
        r#"#!/usr/bin/env bash
hex_bin() { printf '\xff\x00\xfe'; }
wc -c < <(hex_bin)
cat <(printf 'hello') | tr a-z A-Z
kx=("Kx=ECDH")
kx[0]+=" 253"
echo "${kx[0]}"
callee() {
    local ret=""
    local i=0
    if true; then ret=""; fi
    i=$(( i + ret + 1 ))
}
caller() {
    local -i ret=7
    callee
    echo "ret=$ret"
}
caller
"#,
    )
    .expect("write main_r7");
    let res = assert_differential_match(&main);
    let _ = std::fs::remove_dir_all(&dir);
    res.expect("r7 differential match");
}

#[test]
fn differential_arith_for_continue_runs_step() {
    let dir = std::env::temp_dir().join(format!("bash2rust_r8_arith_for_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let main = dir.join("main_arith_for.sh");
    std::fs::write(
        &main,
        r#"#!/usr/bin/env bash
out=""
for (( i=0; i < 6; i++ )); do
    if (( i % 2 == 0 )); then
        continue
    fi
    out+="$i,"
    if (( i == 3 )); then
        break
    fi
done
echo "out=$out:i=$i"
"#,
    )
    .expect("write main_arith_for");
    let res = assert_differential_match(&main);
    let _ = std::fs::remove_dir_all(&dir);
    res.expect("arith_for continue match");
}

#[test]
fn differential_while_true_body_read_with_inner_herestring() {
    let dir = std::env::temp_dir().join(format!("bash2rust_r9_loop_stdin_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let main = dir.join("main_loop_stdin.sh");
    std::fs::write(
        &main,
        r#"#!/usr/bin/env bash
allcookies=$'a=123\nb=BIGIP\nc=ok'
while true; do
    IFS='=' read -r cookiename cookievalue || break
    [[ -z "$cookiename" ]] && break
    if grep -Eq 'BIGIP' <<< "$cookievalue"; then
        echo "hit:$cookiename=$cookievalue"
    else
        echo "skip:$cookiename=$cookievalue"
    fi
done <<< "$allcookies"
echo "done"
"#,
    )
    .expect("write main_loop_stdin");
    let res = assert_differential_match(&main);
    let _ = std::fs::remove_dir_all(&dir);
    res.expect("while body read with inner herestring match");
}

#[test]
fn differential_decl_builtin_preserves_unsplit_ifs_and_glob_rhs() {
    let dir = std::env::temp_dir().join(format!("bash2rust_r10_decl_ifs_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let main = dir.join("main_decl_ifs.sh");
    std::fs::write(
        &main,
        r#"#!/usr/bin/env bash
run_rating() {
    local old_ifs=$IFS sorted_reasons sorted_warnings
    local glob_lit=*
    IFS=':'
    IFS=$old_ifs
    for i in 1 2 3 4; do
        printf "-"
    done
    printf "|[%s]|[%s]\n" "$old_ifs" "$glob_lit"
}
run_rating
"#,
    )
    .expect("write main_decl_ifs");
    let res = assert_differential_match(&main);
    let _ = std::fs::remove_dir_all(&dir);
    res.expect("decl builtin unsplit IFS match");
}
