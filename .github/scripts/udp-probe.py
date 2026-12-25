# Tymczasowe: czy z tej maszyny da się rozmawiać z serwerem po UDP? Pakiet QUIC z nieznaną
# wersją, na który serwer odpowiada listą swoich wersji. Bez logowania i bez zmian na serwerze.
import os, socket, sys, time

host, port = os.environ["SERVER_ADDRESS"].strip().rsplit(":", 1)
packet = bytes([0xC0]) + bytes.fromhex("1a2a3a4a") + bytes([8]) + os.urandom(8) + bytes([8]) + os.urandom(8)
packet = packet.ljust(1200, b"\0")
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.settimeout(5)
answers = 0
for i in range(5):
    start = time.time()
    s.sendto(packet, (host, int(port)))
    try:
        data, _ = s.recvfrom(2048)
        answers += data[1:5] == b"\0\0\0\0"
        print(f"{i + 1}: odpowiedz {len(data)} B po {(time.time() - start) * 1000:.0f} ms")
    except OSError as e:
        print(f"{i + 1}: brak odpowiedzi ({type(e).__name__})")
sys.exit(0 if answers else 1)
