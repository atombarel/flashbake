FROM maven:3.9-eclipse-temurin-21 AS build
WORKDIR /clinic
COPY . .
# This revision only uses releases. Avoid retrying every artifact against
# the extra Spring snapshot and milestone repositories in the upstream POM.
RUN echo '<settings><mirrors><mirror><id>releases</id><url>https://repo.maven.apache.org/maven2</url><mirrorOf>*</mirrorOf></mirror></mirrors></settings>' > /tmp/settings.xml
RUN --mount=type=cache,target=/root/.m2 \
    mvn -s /tmp/settings.xml -B -ntp -DskipTests -Dcyclonedx.skip=true -Dcheckstyle.skip=true \
      -Dproject.build.outputTimestamp=2025-01-01T00:00:00Z package && cp target/*.jar /clinic.jar
FROM eclipse-temurin:21-jre
COPY --from=build /clinic.jar /app/clinic.jar
USER 1001:1001
EXPOSE 8080
ENTRYPOINT ["java","-Xmx512m","-jar","/app/clinic.jar"]
