import 'package:flutter_hbb/models/account_server_config.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('a typed server address becomes the URL the sign-in uses', () {
    expect(normalizeAccountServerUrl('rd.example.net'),
        'https://rd.example.net');
    expect(normalizeAccountServerUrl('  rd.example.net/ '),
        'https://rd.example.net');
    expect(normalizeAccountServerUrl('rd.example.net:8443'),
        'https://rd.example.net:8443');
    // The client rewrites https on 21114 to 443; that port is the API's
    // own plain http.
    expect(normalizeAccountServerUrl('rd.example.net:21114'),
        'http://rd.example.net:21114');
    expect(normalizeAccountServerUrl('http://192.168.1.10:21114'),
        'http://192.168.1.10:21114');
    expect(normalizeAccountServerUrl(''), isNull);
    expect(normalizeAccountServerUrl('ftp://rd.example.net'), isNull);
  });
}
