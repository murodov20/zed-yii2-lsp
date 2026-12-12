<?php
/** @var yii\web\View $this */
$this->title = Yii::$app->name;
?>
<h1><?= Yii::$app->settings->get('title') ?></h1>
<p><?= Yii::t('app', 'Hello') ?></p>
<p><?= Yii::t('app', 'Contact us') ?></p>
