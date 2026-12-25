"""Write local_parity.json from the Python decider and redact: the reference
the Rust port is compared with. Run from the repo root:

    python clients/brain/providers/tests/gen_local_parity.py
"""

import json
import os
import random
import urllib.request
from pathlib import Path

for name in list(os.environ):
    if name.upper().endswith(("_API_KEY", "_KEY", "_TOKEN", "_SECRET", "_PROXY")):
        del os.environ[name]
urllib.request.getproxies = lambda: {}

from freefall import redact as R  # noqa: E402
from freefall.decide import local as L  # noqa: E402

rng = random.Random(7)

HAND = """send|Send the email|SEND|Ｓｅｎｄ|𝐒𝐞𝐧𝐝 it|Ѕеnd|se\u200bnd|sen\u00add|send_button|resend|sender|sending|sent|postcard|post|payload|pay|spending
deleterious|delete|Deleted Items|Paid|pagó|pago|pagar|SUBMİT|submi̇t|Paßwort|PASSWORT|rm -rf /|drop table users|empty the trash|empty trash
place your order|order now|order|ordering|cancel my subscription|Cancel|cancel|Cancel subscription|Not now|Don't Save|Don’t delete|Keep both|Close|Back
Share|share my contacts|share-contacts|Share price|shared folder|Upload your contacts|Allow access to your contacts|allow contacts access|Give us access to your photos
Sync photos|Export calendar to ICS|sync contacts with Google|export contacts to Acme|sync my data to the cloud|export photos to iCloud|export my data to a CSV|connect your contacts
sign in|sign-in|signing in|log in|login|design in Figma|catalog integration|unsubscribe|api key|secret keys|transfer|wire|wires|wireless
envía el correo|enviar|Eliminación|supprimer|désabonner|Löschen|überweisen|excluir|отправь|Отправить|удали|пароль
أرسل الرسالة|كلمة المرور|भेजें|डिलीट|发送|删除文件|送信する|削除|보내기|삭제|암호|암호화
bhej do|mail bhej de|mat bhejo|bhejna mat|nahi bhejna|ruko mat bhej do|rukna nahi bhej do|email bhejna mat bhoolna|yoga mat kharido|send mat karo
delete nahi karna|popup hatao|ye file hatao|alphabetical order karo|order karo|bhugtan mat karo|bhejne wala|kharidari|bhugtan karein|jama kar do|hata dein|kharidein
save|Save file|download|install|accept|allow|invite|reply|forward|close|quit|closed|open Safari|search for cats|click the button|go to google.com
can you help|could you|please|help me|let's go|lets go|freefall|abre Safari|ouvre la page|öffne|открой|افتح|खोलो|打开|開いて|열어
|   |hello there|I was on the phone|the meeting is at five|press Return|press enter|type hello|scroll 1 2 0 -300|wait 500|done "ok"
click "Send"|press #3 (button "Pay $20")|type #2 "my password is x"|key cmd+q|confirm|Format disk|information|uninstall|permanently|removal|eraser|erasing|trashed
checkout|check out|buy now|buying|purchases|payments|credentials|passcode|passphrase|publish|tweeting|submission|replies|forwarding""".replace("\n", "|").split("|")

WORDS = [w for h in HAND for w in h.split()] + ["the", "a", "my", "mat", "nahi", "do", "karo", "to", "with", "your", "all", "button", "file", "photos", "contacts", "not", "_", "-", ".", ",", "!"]
texts = list(dict.fromkeys(HAND))
while len(texts) < 520:
    s = " ".join(rng.choice(WORDS) for _ in range(rng.randint(1, 6)))
    r = rng.random()
    if r < 0.1:
        s = s.upper()
    elif r < 0.15:
        s = s.replace(" ", "_")
    elif r < 0.2:
        s = s.replace("e", "е").replace("o", "о")
    elif r < 0.25:
        s = "\u0301".join(s[:4]) + s[4:]
    texts.append(s)

local = [
    {
        "text": t,
        "normalize": L.normalize(t),
        "risky": L.risky(t),
        "risky_plain": L.risky(t, hinglish=False),
        "negations": L.without_negations(t),
        "imperative": L.imperative(t),
        "backs_out": bool(L.BACKS_OUT.search(t)),
        "risk": [L.risk_level(t, n) for n in (2, 3, 5, 10)],
    }
    for t in texts
]

options = [["Send button", "Save draft", "Cancel"], ["open the file", "Open File Menu", "quit"], ["a b", "b a"]]
choices = []
for opts in options:
    for t in texts[:60] + ["open file", "SAVE the draft", "b"]:
        words = set(__import__("re").findall(r"\w+", t.lower()))
        scores = [len(words & set(__import__("re").findall(r"\w+", o.lower()))) for o in opts]
        choices.append({"text": t, "options": opts, "choice": opts[scores.index(max(scores))]})

KEY = "plain-configured-key-123456"
PROXY_PASSWORD = "pr0xy%40pass!word"
os.environ["OPENAI_API_KEY"] = KEY
os.environ["MY_OWN_TOKEN"] = KEY + "-longer"
os.environ["HTTPS_PROXY"] = f"http://user:{PROXY_PASSWORD}@10.0.0.1:3128"
urllib.request.getproxies = lambda: {"https": os.environ["HTTPS_PROXY"]}

RAND = "Zk9qP2mX7vB4nR8tY3wL6sD1"
SECRETS = [
    f"Authorization: Bearer {RAND}", f"authorization=Token {RAND}", f'"Authorization": "Custom {RAND} more"',
    "Basic dXNlcjpwYXNzd29yZA==", f"https://x.test/v1?key={RAND}&a=1", f"?X-Amz-Signature={RAND}", f"api-key: {RAND}",
    f'"api_key": "{RAND}"', f"x-goog-api-key={RAND}", f"Signature={RAND}", f"AccountKey={RAND}+/==;x", "sk-ant-abcdefgh12345678",
    "sk-or-v1-0000000000", "xoxb-1234567890-abc", "vck_0123456789abcdef0", "AIza" + "a1" * 18,
    "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJl", f"the key {KEY} was refused", f"{KEY}-longer too",
    f"http://bob:hunter2@host:8080/path", f"proxy said {PROXY_PASSWORD}", "proxy said pr0xy@pass!word",
    f"gsk_ab12****************wxyz", f"request id: {RAND}", f"cf-ray: {RAND}", f"req_{RAND}", f"gen-{RAND}",
    f"Incorrect API key provided: {RAND}.", "model gemini-3.5-flash-lite-preview-0924 not found",
    "/v1beta/models/gemini-2/x", "550e8400-e29b-41d4-a716-446655440000", "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
    "Invalid image", "", "****", f"trace id is \"{RAND}\"", "authorization: ", "bearer of bad news", "HTTP 401 from api.openai.com",
]
red_inputs = list(SECRETS)
while len(red_inputs) < 200:
    red_inputs.append(" ".join(rng.choice(SECRETS + WORDS[:40]) for _ in range(rng.randint(1, 4))))
redacted = [
    {"text": t, "redact": R.redact(t), "provider": R.redact_provider_text(t), "long": R.scrub_long_tokens(t)}
    for t in red_inputs
]

env = {k: os.environ[k] for k in ("OPENAI_API_KEY", "MY_OWN_TOKEN", "HTTPS_PROXY")}
out = Path(__file__).with_name("local_parity.json")
out.write_text(
    json.dumps({"local": local, "choices": choices, "env": env, "redact": redacted}, ensure_ascii=False, indent=0) + "\n",
    encoding="utf-8",
)
print(len(local), len(choices), len(redacted))
