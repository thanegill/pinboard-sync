# Checks what linkding's API does, then runs pinboard-sync against it.
self:
{ pkgs, lib, ... }:
let
  # Stands in for api.github.com, so that `sync` has something to write.
  githubCertificate =
    pkgs.runCommand "github-certificate" { nativeBuildInputs = [ pkgs.openssl ]; }
      ''
        mkdir "$out"
        openssl req -x509 -newkey rsa:2048 -nodes -days 36500 -subj /CN=api.github.com \
          -addext subjectAltName=DNS:api.github.com -keyout "$out/key.pem" -out "$out/cert.pem"
      '';
  star = name: fields: {
    starred_at = "2015-06-07T08:09:10Z";
    repo = {
      full_name = "o/${name}";
      html_url = "https://github.com/o/${name}";
    }
    // fields;
  };
  stars = [
    (star "new" {
      description = "A thing";
      homepage = "https://example.com/home";
      language = "Rust";
    })
    (star "plain" { })
    (star "held" { description = "not this"; })
    (star "archived" { description = "not this"; })
  ];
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

    networking.hosts."127.0.0.1" = [ "api.github.com" ];
    security.pki.certificateFiles = [ "${githubCertificate}/cert.pem" ];
    services.nginx = {
      enable = true;
      virtualHosts."api.github.com" = {
        onlySSL = true;
        sslCertificate = "${githubCertificate}/cert.pem";
        sslCertificateKey = "${githubCertificate}/key.pem";
        extraConfig = "default_type application/json;";
        locations."= /user/starred".alias = "${jsonFile "stars" stars}/stars";
        locations."= /gists/starred".alias = "${jsonFile "gists" [ ]}/gists";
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

      with subtest("pinboard-sync adds what linkding lacks and changes nothing it holds"):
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

          machine.succeed(f"{TOOL} sync --all")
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

          machine.succeed(f"{TOOL} sync --all")
          same(held(), after)

      with subtest("pinboard-sync backs up every bookmark, archived ones too"):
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
    '';
}
