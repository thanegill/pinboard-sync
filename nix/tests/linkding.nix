# Checks what linkding's API does, then runs saved-bookmark-sync against it.
self:
{ pkgs, lib, ... }:
let
  # Stands in for api.github.com and api.pinboard.in, so that `sync` and `import` have
  # something to write.
  apiCertificate = pkgs.runCommand "api-certificate" { nativeBuildInputs = [ pkgs.openssl ]; } ''
    mkdir "$out"
    openssl req -x509 -newkey rsa:2048 -nodes -days 36500 -subj /CN=api.github.com \
      -addext subjectAltName=DNS:api.github.com,DNS:api.pinboard.in \
          -keyout "$out/key.pem" -out "$out/cert.pem"
  '';
  star = name: fields: {
    starred_at = "2015-06-07T08:09:10Z";
    repo = {
      full_name = "o/${name}";
      html_url = "https://github.com/o/${name}";
    }
    // fields;
  };
  # Its tag is over linkding's 64 characters.
  longLanguage = lib.strings.replicate 70 "x";
  stars = [
    (star "new" {
      description = "A thing";
      homepage = "https://example.com/home";
      language = "Rust";
    })
    (star "plain" { language = longLanguage; })
    (star "held" { description = "not this"; })
    (star "archived" { description = "not this"; })
  ];
  # What a lookup of each repo answers: `cleanup` moves a bookmark to the name it has now.
  repos =
    lib.mapAttrs' (name: now: lib.nameValuePair "repos/o/${name}" (star now { }).repo) {
      old = "renamed";
      copied-old = "copied";
      copied = "copied";
      archived-old = "active-now";
      active-now = "active-now";
      merged-old = "spelled";
      spelled = "spelled";
      pair-a = "pair";
      pair-b = "pair";
      left-old = "left";
      left = "left";
      twin-a = "twin";
      twin-b = "twin";
      twin = "twin";
      held = "held";
      archived = "archived";
    }
    // {
      "repos/o/new" = (lib.head stars).repo;
      "repos/o/plain" = (star "plain" { language = longLanguage; }).repo;
      "repos/o/ruled" = (star "ruled" { language = "Rust"; }).repo;
      "repos/o/annotated" = (star "annotated" { description = "A thing"; }).repo;
    };
  jsonFile = name: value: pkgs.writeTextDir name (builtins.toJSON value);
in
{
  name = "linkding";

  nodes.machine = {
    virtualisation.memorySize = 2048;

    services.linkding = {
      enable = true;
      settings = {
        LD_SUPERUSER_NAME = "tester";
        LD_DISABLE_BACKGROUND_TASKS = "True";
      };
    };

    networking.hosts."127.0.0.1" = [
      "api.github.com"
      "api.pinboard.in"
    ];
    security.pki.certificateFiles = [ "${apiCertificate}/cert.pem" ];
    services.nginx = {
      enable = true;
      virtualHosts."api.github.com" = {
        onlySSL = true;
        sslCertificate = "${apiCertificate}/cert.pem";
        sslCertificateKey = "${apiCertificate}/key.pem";
        extraConfig = "default_type application/json;";
        locations = {
          "= /user/starred".alias = "${jsonFile "stars" stars}/stars";
          "/repos/".root = pkgs.symlinkJoin {
            name = "repos";
            paths = lib.mapAttrsToList jsonFile repos;
          };
          "= /gists/starred".alias = "${jsonFile "gists" [ ]}/gists";
        };
      };
      virtualHosts."api.pinboard.in" = {
        onlySSL = true;
        sslCertificate = "${apiCertificate}/cert.pem";
        sslCertificateKey = "${apiCertificate}/key.pem";
        extraConfig = "default_type application/json;";
        locations."= /v1/posts/all".alias = "/var/lib/pinboard/all.json";
      };
    };
  };

  testScript =
    { nodes, ... }:
    ''
      import json
      import shlex
      from typing import Any
      from urllib.parse import quote

      TOOL = "${lib.getExe self.packages.${pkgs.stdenv.hostPlatform.system}.default}"
      TOOL += " --config /tmp/config.toml"
      PORT = ${toString nodes.machine.services.linkding.port}
      SERVER = f"http://127.0.0.1:{PORT}"
      BASE = f"{SERVER}/api/bookmarks/"
      TOKEN = "0123456789abcdef0123456789abcdef01234567"
      QUIET = "?disable_scraping&disable_html_snapshot"


      def request(method: str, path: str = "", body: Any = None) -> tuple[int, Any]:
          command = [
              "curl", "-sS", "-X", method,
              "-H", f"Authorization: Token {TOKEN}",
              "-w", "\n%{http_code}",
          ]
          if body is not None:
              command += ["-H", "Content-Type: application/json", "-d", json.dumps(body)]
          output = machine.succeed(shlex.join([*command, BASE + path]))
          text, status = output.rsplit("\n", 1)
          return int(status), json.loads(text) if text else None


      def expect(status: int, method: str, path: str = "", body: Any = None) -> Any:
          actual, answer = request(method, path, body)
          assert actual == status, f"{method} {path}: {actual}, not {status}: {answer}"
          return answer


      def create(url: str, **fields: Any) -> Any:
          return expect(201, "POST", QUIET, {"url": url, "title": "title", **fields})


      def same(actual: Any, wanted: Any) -> None:
          assert actual == wanted, f"{actual!r}, not {wanted!r}"


      def held() -> Any:
          """Every bookmark by its URL, archived ones included."""
          listings = [expect(200, "GET", f"{path}?limit=10000") for path in ["", "archived/"]]
          return {b["url"]: b for listing in listings for b in listing["results"]}


      machine.wait_for_unit("linkding.service")
      machine.wait_until_succeeds(f"curl -sSf {SERVER}/health")
      create_token = (
          "from bookmarks.models import ApiToken, User; "
          "user = User.objects.get(username='tester'); "
          f"ApiToken.objects.create(user=user, name='test', key='{TOKEN}')"
      )
      machine.succeed(shlex.join(["linkding-manage", "shell", "-c", create_token]))

      with subtest("the token authenticates and a wrong one does not"):
          same(expect(200, "GET")["count"], 0)
          machine.succeed(
              f"test $(curl -s -o /dev/null -w '%{{http_code}}' -H 'Authorization: Token no' {BASE}) = 401"
          )

      with subtest("create keeps the date and every field, sorting the tags"):
          made = create(
              "https://example.com/fields",
              notes="> quoted",
              description="mine",
              tag_names=["two", "one"],
              unread=True,
              shared=True,
              date_added="2015-06-07T08:09:10Z",
          )
          stored = expect(200, "GET", f"{made['id']}/")
          same(stored["url"], "https://example.com/fields")
          same(stored["title"], "title")
          same(stored["date_added"], "2015-06-07T08:09:10Z")
          same(stored["notes"], "> quoted")
          same(stored["description"], "mine")
          same(stored["tag_names"], ["one", "two"])
          same((stored["unread"], stored["shared"]), (True, True))

      with subtest("linkding says that it takes the date of a new bookmark"):
          taken = expect(200, "OPTIONS")["actions"]["POST"]["date_added"]
          same(taken["read_only"], False)

      with subtest("creating a normalized duplicate keeps id, URL and date and resets the rest"):
          first = create(
              "https://example.com/dup/?b=2&a=1",
              title="lost",
              notes="lost",
              description="lost",
              tag_names=["lost"],
              unread=True,
              shared=True,
              date_added="2015-06-07T08:09:10Z",
          )
          create("https://EXAMPLE.com/dup?a=1&b=2", date_added="2020-01-01T00:00:00Z")
          stored = expect(200, "GET", f"{first['id']}/")
          same(stored["url"], first["url"])
          same(stored["date_added"], first["date_added"])
          same(stored["title"], "title")
          same((stored["notes"], stored["description"], stored["tag_names"]), ("", "", []))
          same((stored["unread"], stored["shared"]), (False, False))

      with subtest("linkding tells URLs apart as the pairs our own comparison is tested on say"):
          normalize = (
              "import json; from bookmarks.utils import normalize_url; "
              "pairs = json.load(open('${../../src/linkding/url_pairs.json}')); "
              "counts = {kind: [[urls, len({normalize_url(url) for url in urls})] "
              "for urls in groups] for kind, groups in pairs.items()}; "
              "open('/var/lib/linkding/counts.json', 'w').write(json.dumps(counts))"
          )
          machine.succeed(shlex.join(["linkding-manage", "shell", "-c", normalize]))
          counts = json.loads(machine.succeed("cat /var/lib/linkding/counts.json"))
          assert counts["same"] and counts["apart"], counts
          for urls, distinct in counts["same"]:
              assert distinct == 1, f"linkding tells {urls} apart"
          for urls, distinct in counts["apart"]:
              assert distinct == len(urls), f"linkding reads {urls} as one"

      with subtest("scheme and fragment tell bookmarks apart"):
          ids = {
              create(url)["id"]
              for url in ["https://example.com/x", "http://example.com/x", "https://example.com/x#f"]
          }
          same(len(ids), 3)

      with subtest("patch moves in place, keeping every field it was not sent"):
          moved = create(
              "https://example.com/move",
              notes="kept",
              description="kept",
              tag_names=["kept"],
              unread=True,
              shared=True,
          )
          path = f"{moved['id']}/"
          before = expect(200, "GET", path)
          expect(200, "PATCH", path, {"url": "https://example.com/moved"})
          after = expect(200, "GET", path)
          same(after["url"], "https://example.com/moved")
          changed = {key for key in before if before[key] != after[key]}
          same(changed, {"url", "web_archive_snapshot_url", "date_modified"})

      with subtest("check finds a moved bookmark by its new normalized URL only"):
          check = "check/?url=" + quote("https://example.com/", safe="")
          same(expect(200, "GET", check + "moved%2F")["bookmark"]["id"], moved["id"])
          same(expect(200, "GET", check + "move")["bookmark"], None)

      with subtest("patch can set the date added"):
          dated = {"date_added": "2011-01-02T03:04:05Z"}
          expect(200, "PATCH", f"{moved['id']}/", dated)
          same(expect(200, "GET", f"{moved['id']}/")["date_added"], dated["date_added"])

      with subtest("patch refuses an exact duplicate URL but leaves two that only normalize alike"):
          taken = create("https://example.com/taken/")
          mover = create("https://example.com/mover")
          path = f"{mover['id']}/"
          expect(400, "PATCH", path, {"url": "https://example.com/taken/"})
          expect(200, "PATCH", path, {"url": "https://example.com/taken"})
          same(expect(200, "GET", path)["url"], "https://example.com/taken")
          same(expect(200, "GET", f"{taken['id']}/")["url"], "https://example.com/taken/")

      with subtest("an existing tag's case wins"):
          create("https://example.com/tag1", tag_names=["subreddit:Rust"])
          recased = create("https://example.com/tag2", tag_names=["subreddit:rust"])
          same(recased["tag_names"], ["subreddit:Rust"])

      with subtest("on SQLite, a tag may have more than 64 characters"):
          long = create("https://example.com/long-tag", tag_names=["t" * 70])
          same(long["tag_names"], ["t" * 70])

      with subtest("a title may have 512 characters and no more"):
          same(len(create("https://example.com/longest", title="t" * 512)["title"]), 512)
          long = {"url": "https://example.com/long", "title": "t" * 513}
          same(list(expect(400, "POST", QUIET, long)), ["title"])

      with subtest("archived bookmarks are listed apart and stay archived when overwritten"):
          archived = create("https://example.com/archived", is_archived=True)
          listed = {b["id"] for b in expect(200, "GET", "?limit=1000")["results"]}
          assert archived["id"] not in listed, "the main list holds an archived bookmark"
          apart = expect(200, "GET", "archived/?limit=1000")["results"]
          same([b["id"] for b in apart], [archived["id"]])
          same(create("https://example.com/archived")["is_archived"], True)
          same(expect(200, "PATCH", f"{archived['id']}/", {"notes": "new"})["is_archived"], True)

      with subtest("limit and offset page through every bookmark once"):
          first_page = expect(200, "GET", "?limit=3")
          same(len(first_page["results"]), 3)
          count = first_page["count"]
          assert count > 3, f"{count} bookmarks fit on one page"
          seen: list[int] = []
          while len(seen) < count:
              page = expect(200, "GET", f"?limit=3&offset={len(seen)}&sort=added_asc")["results"]
              assert page, "an empty page before the end"
              seen += [b["id"] for b in page]
          same(len(set(seen)), count)

      with subtest("saved-bookmark-sync adds what linkding lacks and changes nothing it holds"):
          mine = {"notes": "mine", "tag_names": ["mine"], "unread": True}
          create("https://GitHub.com/o/held/", **mine)
          create("https://github.com/o/archived", is_archived=True, **mine)
          before = held()
          config = (
              f'[[linkding]]\nurl = "{SERVER}"\ntoken = "{TOKEN}"\npublic = true\n'
              '[[github]]\ntoken = "synthetic"\n'
              "use_post_date = true\npost_date_max_age_days = 100000\n"
          )
          machine.succeed(f"echo {shlex.quote(config)} > /tmp/config.toml")
          machine.wait_for_unit("nginx.service")

          preview = machine.succeed(f"{TOOL} sync --all --dry-run")
          assert "notes: > A thing" in preview, preview
          same(held(), before)

          report = machine.succeed(f"{TOOL} sync --all 2>&1")
          cut = "lang:" + "x" * 59
          assert f"of https://github.com/o/plain cut to linkding's 64 characters: `{cut}`" in report, report
          after = held()
          same({url: after[url] for url in before}, before)
          new, plain = "https://github.com/o/new", "https://github.com/o/plain"
          same(after.keys() - before.keys(), {new, plain})
          stored = after[new]
          same(stored["title"], "o/new")
          same(stored["notes"], "> A thing\n\nProject homepage: https://example.com/home")
          same(stored["description"], "")
          same(stored["tag_names"], ["author:github:o", "github-star", "lang:rust"])
          same(stored["date_added"], "2015-06-07T08:09:10Z")
          same((stored["unread"], stored["shared"], stored["is_archived"]), (False, True, False))
          same(after[plain]["tag_names"], ["author:github:o", "github-star", cut])

          for command in ["sync --all", "cleanup github"]:
              report = machine.succeed(f"{TOOL} {command} 2>&1")
              assert "characters" not in report, report
              same(held(), after)

      with subtest("cleanup moves and merges by id, loses nothing and settles"):
          rule = (
              "from bookmarks.models import User; "
              "profile = User.objects.get(username='tester').profile; "
              "profile.auto_tagging_rules = 'github.com/o/ruled lang:perl'; profile.save()"
          )
          machine.succeed(shlex.join(["linkding-manage", "shell", "-c", rule]))
          machine.succeed("echo '<p>copy</p>' > /tmp/copy.html")
          date = "2015-06-07T08:09:10Z"


          def star(name: str, page_copy: bool = False, **fields: Any) -> int:
              url = name if name.startswith("https:") else f"https://github.com/o/{name}"
              fields = {"notes": f"{name} note", "date_added": date, **fields}
              made = create(url, **fields)["id"]
              if page_copy:
                  upload = [
                      "curl", "-sSf", "-H", f"Authorization: Token {TOKEN}",
                      "-F", "file=@/tmp/copy.html", f"{BASE}{made}/assets/upload/",
                  ]
                  machine.succeed(shlex.join(upload))
              return made


          def copies(id: int) -> Any:
              return expect(200, "GET", f"{id}/assets/")["results"]


          def by_ids() -> Any:
              return {b["id"]: b for b in held().values()}


          renamed = star("old", page_copy=True, description="mine", unread=True, tag_names=["x"])
          copied, there = star("copied-old", page_copy=True), star("copied")
          archived = star("active-now", is_archived=True, title="archived title")
          active = star("archived-old", title="active title")
          spelled, merged = star("https://GitHub.com/o/spelled/"), star("merged-old")
          first, second = star("pair-a"), star("pair-b", page_copy=True)
          users_tag = "u" * 70
          ruled = star("ruled", tag_names=["github-star", users_tag])
          before, page_copies = by_ids(), copies(renamed)
          same(len(page_copies), 1)

          preview = machine.succeed(f"{TOOL} cleanup github --merge-duplicates --dry-run 2>&1")
          assert "saved page copies on linkding would be lost" in preview, preview
          same(by_ids(), before)

          machine.succeed(f"{TOOL} cleanup github --merge-duplicates")
          after = by_ids()
          same(before.keys() - after.keys(), {active, merged, first})
          same(after.keys() - before.keys(), set())

          changed = {key for key in before[renamed] if before[renamed][key] != after[renamed][key]}
          same(changed, {"url", "web_archive_snapshot_url", "date_modified"})
          same(after[renamed]["url"], "https://github.com/o/renamed")
          same(copies(renamed), page_copies)

          same([after[id] for id in (copied, there)], [before[id] for id in (copied, there)])
          same(len(copies(copied)), 1)

          kept = after[archived]
          same((kept["is_archived"], kept["title"]), (False, "active title"))
          same(kept["notes"], "archived-old note\n\nactive-now note")

          same(after[spelled]["url"], "https://GitHub.com/o/spelled/")
          same(after[spelled]["notes"], "https://GitHub.com/o/spelled/ note\n\nmerged-old note")

          same(after[second]["url"], "https://github.com/o/pair")
          same(after[second]["notes"], "pair-a note\n\npair-b note")
          same(len(copies(second)), 1)

          tags = after[ruled]["tag_names"]
          assert {"lang:perl", "lang:rust", users_tag} <= set(tags), tags

          machine.succeed(f"{TOOL} cleanup github --merge-duplicates")
          same(by_ids(), after)

      with subtest("cleanup leaves duplicates as they are until told to merge them"):
          taken, there = star("left-old", unread=True), star("left")
          shelved, moving = star("twin-a", is_archived=True), star("twin-b")
          before = by_ids()

          preview = machine.succeed(f"{TOOL} cleanup --all --dry-run 2>&1")
          assert "left alone: it is a duplicate of https://github.com/o/left)" in preview, preview
          assert "absorb" not in preview, preview
          same(by_ids(), before)

          machine.succeed(f"{TOOL} cleanup --all")
          after = by_ids()
          same(after.keys(), before.keys())
          same([id for id in before if after[id] != before[id]], [moving])
          same(after[moving]["url"], "https://github.com/o/twin")
          same(after[moving]["notes"], "twin-b note")
          same((after[shelved]["is_archived"], after[taken]["unread"]), (True, True))

          machine.succeed(f"{TOOL} cleanup --all")
          same(by_ids(), after)

          machine.succeed(f"{TOOL} cleanup --all --merge-duplicates")
          same(after.keys() - by_ids().keys(), {taken, shelved})
          for id in (there, moving):
              expect(204, "DELETE", f"{id}/")

      with subtest("cleanup converts its own notes when a setting changes, and no others"):
          fields = {
              "title": "o/annotated",
              "tag_names": ["author:github:o", "github-star"],
              "date_added": date,
          }
          noted = "> A thing\n\nmine"
          annotated = create("https://github.com/o/annotated", notes=noted, **fields)["id"]
          synced = held()["https://github.com/o/new"]["id"]
          # Its note is the link alone, which has no quote to restyle.
          plain = held()["https://github.com/o/plain"]["id"]
          markdown = "> A thing\n\nProject homepage: https://example.com/home"
          html = markdown.replace("> A thing", "<blockquote>A thing</blockquote>")
          same(by_ids()[synced]["notes"], markdown)
          linkding, github = config.split("[[github]]")
          for field, style, note in [
              ("description", "markdown", markdown),
              ("description", "html", html),
              ("notes", "html", html),
              ("description", "html", html),
              ("notes", "markdown", markdown),
          ]:
              settings = f'note_field = "{field}"\nquote_style = "{style}"\n'
              changed_config = f"{linkding}{settings}[[github]]{github}"
              machine.succeed(f"echo {shlex.quote(changed_config)} > /tmp/config.toml")
              before = by_ids()

              preview = machine.succeed(f"{TOOL} cleanup github --dry-run 2>&1")
              assert "https://github.com/o/new" in preview, preview
              old_field = "notes" if before[synced]["notes"] else "description"
              moves = f"move the note from {old_field} to {field}" in preview
              same(moves, field != old_field)
              same(by_ids(), before)

              machine.succeed(f"{TOOL} cleanup github")
              after = by_ids()
              converted = {synced, plain} if field != old_field else {synced}
              same({id for id in before if before[id] != after.get(id)}, converted)
              same(after.keys(), before.keys())
              wanted = {"notes": "", "description": "", field: note}
              same({name: after[synced][name] for name in wanted}, wanted)
              changed = {key for key in after[synced] if before[synced][key] != after[synced][key]}
              same(changed, {field, old_field, "date_modified"})
              same((after[annotated]["notes"], after[annotated]["description"]), (noted, ""))

              machine.succeed(f"{TOOL} cleanup github")
              same(by_ids(), after)

      with subtest("saved-bookmark-sync backs up every bookmark, archived ones too"):
          # One date for all, so linkding's sort by date leaves the order across pages open.
          same_date = (
              "from bookmarks.models import Bookmark, User; "
              "from django.utils import timezone; "
              "user = User.objects.get(username='tester'); now = timezone.now(); "
              "Bookmark.objects.bulk_create([Bookmark(url=f'https://example.com/bulk/{i}', "
              "owner=user, date_added=now, date_modified=now) for i in range(600)])"
          )
          machine.succeed(shlex.join(["linkding-manage", "shell", "-c", same_date]))
          config = f'[[linkding]]\nurl = "{SERVER}"\ntoken = "{TOKEN}"\n'
          machine.succeed(f"echo {shlex.quote(config)} > /tmp/config.toml")

          stored = []
          for listing in ["", "archived/"]:
              stored.append(expect(200, "GET", f"{listing}?limit=10000")["results"])
          active, apart = stored
          assert len(active) > 600 and apart, "too little to back up"
          report = machine.succeed(f"{TOOL} doctor")
          assert f"✓ linkding — {len(active)} bookmark(s), {len(apart)} archived" in report, report

          machine.succeed(f"{TOOL} backup --all --out /tmp/backup")


          def saved(path: str) -> Any:
              return json.loads(machine.succeed(f"cat /tmp/backup/{path}.json"))


          def by_id(bookmarks: Any) -> Any:
              return sorted(bookmarks, key=lambda b: b["id"])


          same(by_id(saved("raw/linkding")), by_id(active))
          same(by_id(saved("raw/linkding-archived")), by_id(apart))
          normalized = saved("normalized/linkding")
          same(
              sorted((b["url"], b["archived"]) for b in normalized),
              sorted((b["url"], b["is_archived"]) for b in active + apart),
          )
          wrong = config.replace(TOKEN, "wrong")
          machine.succeed(f"echo {shlex.quote(wrong)} > /tmp/config.toml")
          assert "so check the token" in machine.fail(f"{TOOL} doctor")

      with subtest("delete removes the bookmark, and again is a 404"):
          expect(204, "DELETE", f"{moved['id']}/")
          expect(404, "DELETE", f"{moved['id']}/")

      with subtest("import copies Pinboard into linkding and changes nothing it holds"):
          pinboard = [
              {
                  "href": "https://github.com/o/new",
                  "description": "o/new",
                  "extended": "<blockquote>A thing</blockquote>\n\n"
                  "Project homepage: https://example.com/home",
                  "tags": "github-star author:github:o lang:rust",
                  "shared": "yes",
              },
              {
                  "href": "https://example.com/import/plain",
                  "description": "\u65e5\u672c <i>&</i> \u00e9t\u00e9",
                  "extended": "<b>bold</b> *text*\r\n\r\nna\u00efve ",
                  "tags": "Rust rust JS \u00e9t\u00e9 " + " ".join(f"t{i}" for i in range(100)),
                  "toread": "yes",
              },
              {"href": "https://example.com/import/untitled", "extended": "long " * 20000},
              {"href": "https://example.com/import/undated", "time": "", "description": "x"},
              {
                  "href": "https://example.com/import/future",
                  "time": "2096-10-02T07:06:40Z",
                  "tags": " ".join("\u00e9" * 64 + end for end in ["a", "b"]),
              },
              {"href": "https://example.com/import/private", "tags": ".mine", "shared": "yes"},
              {"href": "https://EXAMPLE.com/import/held/?b=2&a=1", "description": "other"},
              {"href": "https://example.com/import/archived", "description": "other"},
              {"href": "https://example.com/import/twice", "description": "first"},
              {"href": "https://example.com/import/twice/", "description": "second"},
              {"href": "http://intranet/x", "description": "refused by linkding"},
              {"href": "no url"},
          ]
          exported = [{"time": "2015-06-07T08:09:10Z", **bookmark} for bookmark in pinboard]
          clear = shlex.join([
              "linkding-manage", "shell", "-c",
              "from bookmarks.models import Bookmark, Tag, UserProfile; "
              "Bookmark.objects.all().delete(); Tag.objects.all().delete(); "
              "UserProfile.objects.update(auto_tagging_rules=str())",
          ])
          config = (
              '[[pinboard]]\ntoken = "synthetic:token"\n'
              f'[[linkding]]\nurl = "{SERVER}"\ntoken = "{TOKEN}"\npublic = true\n'
              '[[github]]\ntoken = "synthetic"\n'
          )
          machine.succeed(f"echo {shlex.quote(config)} > /tmp/config.toml")
          IMPORT = f"{TOOL} import --from pinboard --to linkding"


          def answer_from_pinboard(body: str) -> None:
              machine.succeed(f"echo {shlex.quote(body)} > /var/lib/pinboard/all.json")


          def summary(text: str) -> str:
              return next(line for line in text.splitlines() if ": read " in line)


          def restart() -> Any:
              """linkding with two bookmarks alone, which every import must leave as they are."""
              machine.succeed(clear)
              mine = {"notes": "mine", "tag_names": ["mine"], "unread": True}
              create("https://example.com/import/held?a=1&b=2", **mine)
              create("https://example.com/import/archived/", is_archived=True, **mine)
              return held()


          machine.succeed("mkdir -p /var/lib/pinboard")
          before = restart()
          for broken in ["[]", json.dumps(exported)[:-2], "<html>"]:
              answer_from_pinboard(broken)
              machine.fail(IMPORT)
              same(held(), before)

          answer_from_pinboard(json.dumps(exported))
          report = machine.succeed(f"{IMPORT} --dry-run 2>&1")
          assert "import/future cut to linkding's 64 characters" in report, report
          same(held(), before)
          report = machine.fail(f"{IMPORT} 2>&1")
          expected = (
              "read 12 from pinboard: 7 written, 2 already there (2 of them different), "
              "1 left out as the same URL, 2 failed, 0 not tried; of the 7 written, "
              "1 not shared for a private tag"
          )
          assert expected in summary(report), report
          assert TOKEN not in report and "synthetic:token" not in report, report
          for named in ["http://intranet/x", "no url", "import/twice/ is left out", "/undated has no", "/future cut to"]:
              assert named in report, f"{named} in {report}"

          after = held()
          same({url: after[url] for url in before}, before)
          same(len(after), 9)
          plain = after["https://example.com/import/plain"]
          same(plain["title"], "\u65e5\u672c <i>&</i> \u00e9t\u00e9")
          same(plain["notes"], "<b>bold</b> *text*\r\n\r\nna\u00efve")
          same(plain["description"], "")
          same(len(plain["tag_names"]), 103)
          same(plain["date_added"], "2015-06-07T08:09:10Z")
          same((plain["unread"], plain["shared"]), (True, False))
          starred = after["https://github.com/o/new"]
          same(starred["notes"], "> A thing\n\nProject homepage: https://example.com/home")
          same(starred["tag_names"], ["author:github:o", "github-star", "lang:rust"])
          same(starred["shared"], True)
          private = after["https://example.com/import/private"]
          same((private["tag_names"], private["shared"]), ([".mine"], False))
          untitled = after["https://example.com/import/untitled"]
          same((untitled["title"], untitled["notes"]), ("", ("long " * 20000).strip()))
          future = after["https://example.com/import/future"]
          same(future["date_added"], "2096-10-02T07:06:40Z")
          same(future["tag_names"], ["\u00e9" * 64])
          same(after["https://example.com/import/twice"]["title"], "first")

          report = machine.fail(f"{IMPORT} 2>&1")
          assert "0 written, 9 already there (2 of them different), 1 left out" in summary(report), report
          same(held(), after)

      with subtest("sync and cleanup leave what an import copied alone"):
          machine.succeed(f"{TOOL} sync --all --destination linkding")
          synced = held()
          same({url: synced[url] for url in after}, after)
          same(
              synced.keys() - after.keys(),
              {f"https://github.com/o/{name}" for name in ["plain", "held", "archived"]},
          )
          machine.succeed(f"{TOOL} cleanup github --destination linkding")
          same(held(), synced)

      with subtest("import maps the fields as told, and cleanup undoes only what it warned of"):
          before = restart()
          # The refused ones aside, so that it succeeds.
          answer_from_pinboard(json.dumps(exported[:-2]))
          options = (
              "--note-field description --public always --toread never --toread-tag later "
              "--drop-tag github-star --rename-tag js=javascript --add-tag imported --date now"
          )
          report = machine.succeed(f"{IMPORT} {options} 2>&1")
          assert "1 not shared for a private tag, 5 shared though private on Pinboard" in report, report
          assert "will move there from `description` the notes" in report, report
          assert "no longer knows the stars and gists" in report, report
          after = held()
          same({url: after[url] for url in before}, before)
          same(len(after), 9)
          plain = after["https://example.com/import/plain"]
          same((plain["notes"], plain["description"][:4]), ("", "<b>b"))
          same((plain["unread"], plain["shared"]), (False, True))
          assert {"javascript", "later", "imported"} <= set(plain["tag_names"]), plain
          assert "js" not in [tag.lower() for tag in plain["tag_names"]], plain
          assert plain["date_added"] > "2025", plain
          starred = after["https://github.com/o/new"]
          same(starred["tag_names"], ["author:github:o", "imported", "lang:rust"])
          same(after["https://example.com/import/private"]["shared"], False)

          report = machine.succeed(f"{IMPORT} {options} 2>&1")
          assert "0 written, 9 already there (2 of them different), 1 left out" in summary(report), report
          same(held(), after)

          machine.succeed(f"{TOOL} cleanup github --destination linkding")
          cleaned = held()
          same({url for url in after if after[url] != cleaned.get(url)}, {starred["url"]})
          moved = {**starred, "notes": starred["description"], "description": ""}
          same(
              {**cleaned[starred["url"]], "date_modified": None}, {**moved, "date_modified": None}
          )
          same(cleaned.keys(), after.keys())
    '';
}
