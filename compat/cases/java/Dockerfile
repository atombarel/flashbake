FROM eclipse-temurin:21-jdk AS build
WORKDIR /src
COPY Total.java .
RUN javac -d classes Total.java && jar --create --date=2024-01-01T00:00:00Z --file /total.jar --main-class Total -C classes .
FROM eclipse-temurin:21-jre
COPY --from=build /total.jar /app/total.jar
USER 1001:1001
ENTRYPOINT ["java", "-jar", "/app/total.jar"]
