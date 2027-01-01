import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpRequest.BodyPublishers;
import java.net.http.HttpResponse.BodyHandlers;

class Client {
    public static void main(String[] args) throws Exception {
        var body = BodyPublishers.ofByteArray(System.in.readAllBytes());
        var request = HttpRequest.newBuilder(URI.create(args[0])).POST(body).build();
        var reply = HttpClient.newHttpClient().send(request, BodyHandlers.ofByteArray());
        System.out.write(reply.body());
        System.out.flush();
    }
}
